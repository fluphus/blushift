//! 原生文件 / 目录选择器（Win32 通用对话框；raw FFI，**不新增 crate**）。
//!
//! ## 命令
//! - [`dialog_pick_file`]：`GetOpenFileNameW`（`OPENFILENAMEW`）选择**单个已存在文件**；
//!   支持 `title` / `defaultPath` / `filters`（`{ name, extensions[] }`）；
//! - [`dialog_pick_folder`]：`SHBrowseForFolderW`（`BROWSEINFOW`）选择**已存在目录**；
//!   支持 `title` / `defaultPath`（新式对话框 + 编辑框，默认路径由 `BFFM_SETSELECTIONW` 预选）。
//!
//! 两者 owner 均为 `GetForegroundWindow()`；用户取消 → `Ok(None)`（**不是错误**）；
//! 失败 → `Err("[DIALOG_*] 中文说明")`（与仓库其它模块的 `[CODE] 中文说明` 风格一致）。
//!
//! ## 安全边界（产品层缺口「无系统文件/目录选择器」）
//! - Windows：只打开系统通用对话框，**不执行任何命令、不启动进程、不访问光驱/网络**；
//! - Unix：只启动用户已安装的 `zenity` / `kdialog`，**参数数组、无 shell**（路径不会被解释
//!   成 shell 语法），本模块不访问光驱/网络；
//! - 对话框返回路径后原样回传，本模块**不做存在性/类型检查**（由后续消费命令自行校验；
//!   文件对话框带 `OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST`，选择阶段即要求存在）；
//! - 所有字符串转 NUL 结尾 UTF-16（Win32 路径）或 UTF-8 参数（Unix）；标题/路径/过滤器均有
//!   长度上限与非法字符（NUL）校验；
//! - 不写日志/不打印路径（避免个人目录信息进入日志）。
//!
//! ## 平台
//! - Windows：Win32 通用对话框（raw FFI，不链接 windows-rs）；
//! - Linux/其它 Unix：`unix_dialog` 模块调用 `zenity` / `kdialog`（纯 `std::process::Command`，
//!   无新 crate、无 shell）；两者都未安装时返回 `[DIALOG_UNAVAILABLE]` 中文提示，
//!   引导用户安装或直接在输入框填写路径。
//!
//! ## 测试（**绝不弹真实窗口**）
//! 单测只覆盖纯逻辑与 FFI 结构体布局（测试环境无交互桌面，任何真实对话框调用都会卡住 CI）：
//! - `OPENFILENAMEW` / `BROWSEINFOW` 的 x64 尺寸与关键字段偏移（与 Windows SDK 对齐）；
//! - 过滤器归一化（`["mkv","*.mp4"]` → `*.mkv;*.mp4`）与双 NUL 结尾 `lpstrFilter` 构造；
//! - zenity / kdialog 的 argv 构造（Windows 上也跑，**只构造参数、不启动进程**）；
//! - 标题/默认路径的 NUL/长度校验、UTF-16 返回值 NUL 结尾检查、错误码中文映射；
//! - Tauri invoke 的 camelCase 反序列化（`defaultPath` → `default_path`）。
//!
//! ## 已知限制
//! - 目录路径经 `SHGetPathFromIDListW` 返回，受系统 `MAX_PATH`（260）限制：超长目录会返回
//!   中文错误（不静默截断）；文件路径缓冲区为 32768 个 UTF-16 码元，覆盖 Win32 长路径上限；
//! - 对话框在 Tauri blocking 线程池执行（不冻结 WebView2）；owner 取
//!   `GetForegroundWindow()`，若命令触发瞬间应用不在前台，对话框可能不模态于应用窗口；
//! - 默认路径不检查磁盘（不访问文件系统）；非法/不存在时由系统对话框自行回退；
//! - `SHBrowseForFolderW` 的 `BIF_NEWDIALOGSTYLE` 依赖 COM STA：本模块在调用线程
//!   `CoInitializeEx(COINIT_APARTMENTTHREADED)` 并按引用计数配对 `CoUninitialize`。

use serde::Deserialize;

/// 单次文件选择最多允许的过滤器数量（防异常输入构造超大 `lpstrFilter`）。
const MAX_FILTERS: usize = 32;
/// 单个过滤器最多允许的扩展名数量。
const MAX_EXTENSIONS_PER_FILTER: usize = 64;
/// 过滤器显示名的 UTF-16 码元上限。
const MAX_FILTER_NAME_UTF16: usize = 128;
/// 单个扩展名（去掉 `*.` 前缀后）的 UTF-16 码元上限。
const MAX_EXTENSION_UTF16: usize = 64;
/// 对话框标题的 UTF-16 码元上限。
const MAX_TITLE_UTF16: usize = 1024;
/// 路径参数的 UTF-16 码元上限（Win32 路径上限 32767 个 UTF-16 码元）。
const MAX_PATH_UTF16: usize = 32_767;
/// `lpstrFilter`（双 NUL 结尾串）的 UTF-16 码元上限。
const MAX_FILTER_SPEC_UTF16: usize = 16_384;
/// 文件对话框输出缓冲区（字符数，含结尾 NUL；32768 覆盖 Win32 长路径上限）。
#[cfg_attr(not(windows), allow(dead_code))] // 仅 Win32 FFI 使用（非 Windows 构建不链接 comdlg32）
const FILE_BUFFER_CHARS: usize = MAX_PATH_UTF16 + 1;
/// 目录对话框输出缓冲区（`SHGetPathFromIDListW` 要求 ≥ MAX_PATH；给长路径留余量）。
#[cfg_attr(not(windows), allow(dead_code))] // 仅 Win32 FFI 使用（非 Windows 构建不链接 shell32）
const FOLDER_BUFFER_CHARS: usize = MAX_PATH_UTF16 + 1;

/// 非 Windows 构建的统一错误文案：未检测到 zenity / kdialog。
#[cfg_attr(windows, allow(dead_code))] // Windows 构建不会走到（仅单测覆盖文案）
const UNAVAILABLE_ERROR: &str =
    "[DIALOG_UNAVAILABLE] 未找到系统文件选择器（请安装 zenity 或 kdialog，或直接在输入框填写路径）";

/// 文件类型过滤器（前端 camelCase：`{ name, extensions: ["mkv", "mp4"] }`）。
///
/// `extensions` 只写扩展名（可带 `*.` / `.` 前缀，如 `"*.mkv"`）；空数组 = `*.*`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DialogFilter {
    /// 显示给用户的类型名（如「视频文件」）；不能为空。
    pub name: String,
    /// 扩展名列表；非空时构造 `*.ext1;*.ext2` 模式。
    pub extensions: Vec<String>,
}

/// `dialog_pick_file` 的选项（全部可选；缺省 = 系统默认标题/目录/无过滤器）。
///
/// 字段 camelCase：`title` / `defaultPath` / `filters`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PickFileOptions {
    /// 对话框标题。
    pub title: Option<String>,
    /// 默认路径（绝对路径；文件路径会预填到文件名框，目录会作为初始目录）。
    pub default_path: Option<String>,
    /// 文件类型过滤器列表（按顺序显示；第一项为默认选中）。
    pub filters: Option<Vec<DialogFilter>>,
}

/// `dialog_pick_folder` 的选项（全部可选）。
///
/// 字段 camelCase：`title` / `defaultPath`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PickFolderOptions {
    /// 对话框标题。
    pub title: Option<String>,
    /// 默认（预选）目录；不存在时系统对话框自行回退，本模块不检查磁盘。
    pub default_path: Option<String>,
}

/// 选择单个文件（`GetOpenFileNameW`；用户取消返回 `Ok(None)`）。
///
/// 参数：`{ options?: { title?, defaultPath?, filters?: [{ name, extensions[] }] } }`。
/// 返回：选中文件的绝对路径；取消 → `null`。
/// 阻塞：对话框打开期间在 blocking 线程池等待，不冻结 WebView2。
pub async fn dialog_pick_file(options: Option<PickFileOptions>) -> Result<Option<String>, String> {
    let options = options.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || pick_file_blocking(options))
        .await
        .map_err(|error| format!("[DIALOG_FAILED] 文件选择器任务异常终止：{error}"))?
}

/// 选择单个目录（`SHBrowseForFolderW`；用户取消返回 `Ok(None)`）。
///
/// 参数：`{ options?: { title?, defaultPath? } }`。
/// 返回：选中目录的绝对路径；取消 → `null`。
pub async fn dialog_pick_folder(
    options: Option<PickFolderOptions>,
) -> Result<Option<String>, String> {
    let options = options.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || pick_folder_blocking(options))
        .await
        .map_err(|error| format!("[DIALOG_FAILED] 目录选择器任务异常终止：{error}"))?
}

/// `dialog_pick_file` 的同步实现（blocking 线程调用；单测不调用，避免弹真实窗口）。
fn pick_file_blocking(options: PickFileOptions) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        // Windows 路径保持改造前完全一致：校验 → NUL 结尾 UTF-16 → lpstrFilter。
        let title = wide_text(options.title.as_deref(), "标题", MAX_TITLE_UTF16)?;
        let default_path = wide_text(options.default_path.as_deref(), "默认路径", MAX_PATH_UTF16)?;
        let filters = normalize_filters(options.filters.as_deref())?;
        let filter_spec = build_filter_spec(&filters)?;
        imp::pick_file(
            title.as_deref(),
            default_path.as_deref(),
            filter_spec.as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        let title = validated_text(options.title.as_deref(), "标题", MAX_TITLE_UTF16)?;
        let default_path =
            validated_text(options.default_path.as_deref(), "默认路径", MAX_PATH_UTF16)?;
        let filters = normalize_filters(options.filters.as_deref())?;
        unix_dialog::pick_file(title.as_deref(), default_path.as_deref(), &filters)
    }
}

/// `dialog_pick_folder` 的同步实现（blocking 线程调用；单测不调用，避免弹真实窗口）。
fn pick_folder_blocking(options: PickFolderOptions) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let title = wide_text(options.title.as_deref(), "标题", MAX_TITLE_UTF16)?;
        let default_path = wide_text(options.default_path.as_deref(), "默认路径", MAX_PATH_UTF16)?;
        imp::pick_folder(title.as_deref(), default_path.as_deref())
    }
    #[cfg(not(windows))]
    {
        let title = validated_text(options.title.as_deref(), "标题", MAX_TITLE_UTF16)?;
        let default_path =
            validated_text(options.default_path.as_deref(), "默认路径", MAX_PATH_UTF16)?;
        unix_dialog::pick_folder(title.as_deref(), default_path.as_deref())
    }
}

/// 校验文本并返回 trim 后的 `String`（`None`/空白 → `None`）。
///
/// 拒绝内嵌 NUL（会把 C 字符串/进程参数提前截断）与超长输入；长度按 UTF-16 码元计
/// （与 Win32 一致；Unix 侧沿用同一上限，保证两端行为一致）。
fn validated_text(
    value: Option<&str>,
    label: &str,
    max_utf16: usize,
) -> Result<Option<String>, String> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] {label}包含非法 NUL 字符：请移除后重试"
        ));
    }
    let units = trimmed.encode_utf16().count();
    if units > max_utf16 {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] {label}过长（{units} 个 UTF-16 码元，上限 {max_utf16}）：请缩短后重试"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// 校验文本并转成 NUL 结尾 UTF-16（`None`/空白 → `None`）。
#[cfg_attr(not(windows), allow(dead_code))] // Win32 参数 + 单测；Unix 生产路径不用 UTF-16
fn wide_text(
    value: Option<&str>,
    label: &str,
    max_utf16: usize,
) -> Result<Option<Vec<u16>>, String> {
    Ok(validated_text(value, label, max_utf16)?.map(|text| {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        wide
    }))
}

/// 归一化后的过滤器（`patterns` 已是 Win32 分号分隔模式，如 `*.mkv;*.mp4`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedFilter {
    name: String,
    patterns: String,
}

/// 校验并归一化前端过滤器（纯逻辑；不访问文件系统）。
fn normalize_filters(filters: Option<&[DialogFilter]>) -> Result<Vec<NormalizedFilter>, String> {
    let Some(filters) = filters else {
        return Ok(Vec::new());
    };
    if filters.len() > MAX_FILTERS {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] 文件类型过滤器过多（{} 个，上限 {MAX_FILTERS} 个）",
            filters.len()
        ));
    }
    let mut normalized = Vec::with_capacity(filters.len());
    for (index, filter) in filters.iter().enumerate() {
        let name = filter.name.trim();
        if name.is_empty() {
            return Err(format!(
                "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的 name 不能为空",
                index + 1
            ));
        }
        if name.contains('\0') {
            return Err(format!(
                "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的 name 包含非法 NUL 字符",
                index + 1
            ));
        }
        if name.encode_utf16().count() > MAX_FILTER_NAME_UTF16 {
            return Err(format!(
                "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的 name 过长（上限 {MAX_FILTER_NAME_UTF16} 个 UTF-16 码元）",
                index + 1
            ));
        }
        if filter.extensions.len() > MAX_EXTENSIONS_PER_FILTER {
            return Err(format!(
                "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的扩展名过多（{} 个，上限 {MAX_EXTENSIONS_PER_FILTER} 个）",
                index + 1,
                filter.extensions.len()
            ));
        }
        let mut patterns = Vec::new();
        for extension in &filter.extensions {
            if let Some(pattern) = normalize_extension(extension, index)? {
                patterns.push(pattern);
            }
        }
        if patterns.is_empty() {
            // 空扩展名列表 = 不过滤（与 Windows「所有文件 *.*」一致）。
            patterns.push("*.*".to_string());
        }
        normalized.push(NormalizedFilter {
            name: name.to_string(),
            patterns: patterns.join(";"),
        });
    }
    Ok(normalized)
}

/// 单个扩展名 → Win32 模式（`mkv` / `*.mkv` / `.mkv` → `*.mkv`；空 → `None`）。
fn normalize_extension(extension: &str, filter_index: usize) -> Result<Option<String>, String> {
    let trimmed = extension.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // 分号是 Win32 模式分隔符、路径分隔符会把「文件名」误当路径：直接拒绝（不静默清理）。
    let has_illegal = trimmed
        .chars()
        .any(|character| matches!(character, '\0' | ';' | '/' | '\\'));
    if has_illegal {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的扩展名非法（不能包含 NUL、分号或路径分隔符）：{trimmed:?}",
            filter_index + 1
        ));
    }
    let stripped = trimmed
        .strip_prefix("*.")
        .or_else(|| trimmed.strip_prefix('.'))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return Ok(None);
    }
    if stripped == "*" || stripped == "*.*" {
        return Ok(Some("*.*".to_string()));
    }
    if stripped.encode_utf16().count() > MAX_EXTENSION_UTF16 {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] 第 {} 个文件类型过滤器的扩展名过长（上限 {MAX_EXTENSION_UTF16} 个 UTF-16 码元）",
            filter_index + 1
        ));
    }
    Ok(Some(format!("*.{stripped}")))
}

/// 构造 `OPENFILENAMEW.lpstrFilter`：`name\0pattern\0…\0`（**双 NUL 结尾**）。
///
/// 无过滤器 → `None`（`lpstrFilter` 传 NULL，系统显示 All files）。
#[cfg_attr(not(windows), allow(dead_code))] // Win32 参数 + 单测；Unix 用 argv 过滤器
fn build_filter_spec(filters: &[NormalizedFilter]) -> Result<Option<Vec<u16>>, String> {
    if filters.is_empty() {
        return Ok(None);
    }
    let mut spec = Vec::new();
    for filter in filters {
        for part in [filter.name.as_str(), filter.patterns.as_str()] {
            spec.extend(part.encode_utf16());
            spec.push(0);
        }
    }
    spec.push(0);
    if spec.len() > MAX_FILTER_SPEC_UTF16 {
        return Err(format!(
            "[DIALOG_INVALID_OPTIONS] 文件类型过滤器总长度超出上限（{} 个 UTF-16 码元，上限 {MAX_FILTER_SPEC_UTF16}）：请减少过滤器或缩短名称",
            spec.len()
        ));
    }
    Ok(Some(spec))
}

/// 通用对话框输出缓冲区（NUL 结尾 UTF-16）→ Rust 字符串。
///
/// 缓冲区**必须**含 NUL：找不到 → 说明系统返回的路径超过缓冲区上限（不静默截断）；
/// 空串/无法无损转 UTF-8（孤立代理项）→ 中文错误（避免把错误路径传给后续命令）。
#[cfg_attr(not(windows), allow(dead_code))] // Win32 输出解析 + 单测
fn utf16_null_terminated_to_string(buffer: &[u16], label: &str) -> Result<String, String> {
    let Some(length) = buffer.iter().position(|unit| *unit == 0) else {
        return Err(format!(
            "[DIALOG_PATH_TOO_LONG] {label}超出缓冲区上限（对话框未返回 NUL 结尾结果）：请选择更短的路径"
        ));
    };
    if length == 0 {
        return Err(format!("[DIALOG_FAILED] 对话框返回了空{label}"));
    }
    String::from_utf16(&buffer[..length]).map_err(|error| {
        format!("[DIALOG_FAILED] {label}包含无法转换为 UTF-8 的字符（{error}）：请改用其它路径")
    })
}

/// `CommDlgExtendedError()` → 中文可读错误（稳定码前缀 + 扩展错误码，便于排查）。
#[cfg_attr(not(windows), allow(dead_code))] // Win32 专属；Unix 仅单测回放错误码映射
fn describe_comm_dlg_error(code: u32) -> String {
    // `commdlg.h`：通用对话框扩展错误码（GetOpenFileNameW 失败且用户未取消时返回）。
    const CDERR_DIALOGFAILURE: u32 = 0xFFFF;
    const CDERR_STRUCTSIZE: u32 = 0x0001;
    const CDERR_INITIALIZATION: u32 = 0x0002;
    const CDERR_NOTEMPLATE: u32 = 0x0003;
    const CDERR_NOHINSTANCE: u32 = 0x0004;
    const CDERR_LOADSTRFAILURE: u32 = 0x0005;
    const CDERR_FINDRESFAILURE: u32 = 0x0006;
    const CDERR_LOADRESFAILURE: u32 = 0x0007;
    const CDERR_LOCKRESFAILURE: u32 = 0x0008;
    const CDERR_MEMALLOCFAILURE: u32 = 0x0009;
    const CDERR_MEMLOCKFAILURE: u32 = 0x000A;
    const CDERR_NOHOOK: u32 = 0x000B;
    const CDERR_REGISTERMSGFAIL: u32 = 0x000C;
    const FNERR_SUBCLASSFAILURE: u32 = 0x3001;
    const FNERR_INVALIDFILENAME: u32 = 0x3002;
    const FNERR_BUFFERTOOSMALL: u32 = 0x3003;

    let (stable, detail) = match code {
        CDERR_DIALOGFAILURE => ("DIALOG_FAILED", "通用对话框内部错误"),
        CDERR_STRUCTSIZE => (
            "DIALOG_FAILED",
            "文件对话框结构尺寸非法（内部错误，请反馈日志）",
        ),
        CDERR_INITIALIZATION => (
            "DIALOG_FAILED",
            "文件对话框初始化失败（内存不足或系统资源紧张）",
        ),
        CDERR_NOTEMPLATE => ("DIALOG_FAILED", "文件对话框模板不存在（内部错误）"),
        CDERR_NOHINSTANCE => ("DIALOG_FAILED", "文件对话框缺少实例句柄（内部错误）"),
        CDERR_LOADSTRFAILURE => ("DIALOG_FAILED", "加载文件对话框字符串资源失败"),
        CDERR_FINDRESFAILURE => ("DIALOG_FAILED", "查找文件对话框资源失败"),
        CDERR_LOADRESFAILURE => ("DIALOG_FAILED", "加载文件对话框资源失败"),
        CDERR_LOCKRESFAILURE => ("DIALOG_FAILED", "锁定文件对话框资源失败"),
        CDERR_MEMALLOCFAILURE => ("DIALOG_FAILED", "文件对话框内存分配失败"),
        CDERR_MEMLOCKFAILURE => ("DIALOG_FAILED", "文件对话框内存锁定失败"),
        CDERR_NOHOOK => ("DIALOG_FAILED", "文件对话框钩子回调非法（内部错误）"),
        CDERR_REGISTERMSGFAIL => ("DIALOG_FAILED", "注册文件对话框消息失败"),
        FNERR_SUBCLASSFAILURE => ("DIALOG_FAILED", "无法子类化文件对话框控件（内存不足）"),
        FNERR_INVALIDFILENAME => (
            "DIALOG_INVALID_FILENAME",
            "默认文件名/路径非法或不存在：请清空默认路径后重试",
        ),
        FNERR_BUFFERTOOSMALL => (
            "DIALOG_PATH_TOO_LONG",
            "所选文件路径超出缓冲区上限：请选择更短的路径",
        ),
        _ => ("DIALOG_FAILED", "文件对话框未知错误"),
    };
    format!("[{stable}] 打开文件选择器失败（CommDlg 扩展错误 0x{code:04X}）：{detail}")
}

/// Unix 桌面原生选择器：`zenity`（GTK）/ `kdialog`（KDE），纯 `std::process::Command` 参数数组。
///
/// 约束：
/// - **零新 crate、零 shell**：参数逐项传给 `Command::args`，路径不会被 shell 解释；
/// - `cfg(any(not(windows), test))`：生产仅 Unix 编译；Windows 测试构建也编译，
///   以便纯 argv 构造单测可在 Windows 上运行（**测试绝不启动真实对话框**）；
/// - 退出码 `0` + 非空路径 = 选中；退出码 `1` = 用户取消（`Ok(None)`，不是错误）；
/// - 两种选择器都不存在时返回 [`UNAVAILABLE_ERROR`]（引导安装 zenity/kdialog 或直接填路径）。
#[cfg(any(not(windows), test))]
#[cfg_attr(windows, allow(dead_code))] // Windows 测试构建仅 argv 单测使用，不调用 spawn
mod unix_dialog {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::{NormalizedFilter, UNAVAILABLE_ERROR};

    /// 支持的系统选择器（zenity 优先；KDE/无 GTK 环境回退 kdialog）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Picker {
        Zenity,
        Kdialog,
    }

    impl Picker {
        fn program_name(self) -> &'static str {
            match self {
                Self::Zenity => "zenity",
                Self::Kdialog => "kdialog",
            }
        }
    }

    /// `PATH` 缺失/被裁剪时仍检查的常见系统目录（桌面会话的 PATH 往往很短）。
    const FALLBACK_BIN_DIRS: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];

    /// 在目录列表里查找文件（只做 `is_file`，不执行；空目录项跳过）。
    fn find_in_dirs(path_dirs: &[PathBuf], file_name: &str) -> Option<PathBuf> {
        path_dirs
            .iter()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join(file_name))
            .find(|candidate| candidate.is_file())
    }

    /// 从给定目录列表探测选择器（纯文件检查；单测用临时目录，不落真实 `PATH`）。
    pub(super) fn detect_from_dirs(path_dirs: &[PathBuf]) -> Option<(Picker, PathBuf)> {
        for picker in [Picker::Zenity, Picker::Kdialog] {
            if let Some(path) = find_in_dirs(path_dirs, picker.program_name()) {
                return Some((picker, path));
            }
        }
        None
    }

    /// 生产探测：`PATH`（仅绝对目录）+ 常见系统 bin（去重）。
    fn detect() -> Option<(Picker, PathBuf)> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|value| {
                std::env::split_paths(&value)
                    .filter(|dir| dir.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        for raw in FALLBACK_BIN_DIRS {
            let dir = PathBuf::from(raw);
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        detect_from_dirs(&dirs)
    }

    /// 归一化过滤器模式 → Unix glob（`*.mkv;*.mp4` → `*.mkv *.mp4`；`*.*` → `*`）。
    fn filter_patterns(patterns: &str) -> String {
        patterns
            .split(';')
            .filter(|pattern| !pattern.is_empty())
            .map(|pattern| if pattern == "*.*" { "*" } else { pattern })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// zenity `--file-filter=<name> | <patterns>`；显示名里的 `|` 会破坏语法，替换为全角。
    fn zenity_filter(filter: &NormalizedFilter) -> String {
        let name = filter.name.replace('|', "｜");
        format!("{name} | {}", filter_patterns(&filter.patterns))
    }

    /// zenity 文件选择参数（不含程序路径）。
    pub(super) fn zenity_file_args(
        title: Option<&str>,
        default_path: Option<&str>,
        filters: &[NormalizedFilter],
    ) -> Vec<String> {
        let mut args = vec!["--file-selection".to_string()];
        if let Some(title) = title {
            args.push(format!("--title={title}"));
        }
        if let Some(path) = default_path {
            args.push(format!("--filename={path}"));
        }
        for filter in filters {
            args.push(format!("--file-filter={}", zenity_filter(filter)));
        }
        args
    }

    /// zenity 目录选择参数（不含程序路径）。
    pub(super) fn zenity_folder_args(
        title: Option<&str>,
        default_path: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec!["--file-selection".to_string(), "--directory".to_string()];
        if let Some(title) = title {
            args.push(format!("--title={title}"));
        }
        if let Some(path) = default_path {
            args.push(format!("--filename={path}"));
        }
        args
    }

    /// kdialog 文件选择参数。
    ///
    /// kdialog 按 `--getopenfilename [startDir] [filter]` 解析位置参数：只给 filter 会被当成
    /// startDir，因此 `start_dir` 必须始终提供（调用方无默认路径时用 `$HOME`）。
    pub(super) fn kdialog_file_args(
        title: Option<&str>,
        start_dir: &str,
        filter: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec!["--getopenfilename".to_string(), start_dir.to_string()];
        if let Some(filter) = filter {
            args.push(filter.to_string());
        }
        if let Some(title) = title {
            args.push("--title".to_string());
            args.push(title.to_string());
        }
        args
    }

    /// kdialog 目录选择参数。
    pub(super) fn kdialog_folder_args(
        title: Option<&str>,
        default_path: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec!["--getexistingdirectory".to_string()];
        if let Some(path) = default_path {
            args.push(path.to_string());
        }
        if let Some(title) = title {
            args.push("--title".to_string());
            args.push(title.to_string());
        }
        args
    }

    /// 多个前端过滤器 → kdialog 单一模式串（kdialog 只接受模式并集，不支持显示名）。
    pub(super) fn kdialog_filter(filters: &[NormalizedFilter]) -> Option<String> {
        let patterns: Vec<String> = filters
            .iter()
            .map(|filter| filter_patterns(&filter.patterns))
            .filter(|patterns| !patterns.is_empty())
            .collect();
        if patterns.is_empty() {
            None
        } else {
            Some(patterns.join(" "))
        }
    }

    /// 当前用户 `HOME`（kdialog 默认起始目录）；没有 HOME 时退回当前目录。
    fn home_dir() -> String {
        std::env::var("HOME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ".".to_string())
    }

    /// 运行选择器并解析 stdout（**不经过 shell**）。
    fn run_picker(program: &Path, args: &[String], label: &str) -> Result<Option<String>, String> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|error| {
                format!(
                    "[DIALOG_FAILED] 无法启动系统文件选择器 {label}（{}）：{error}",
                    program.display()
                )
            })?;
        match output.status.code() {
            Some(0) => {
                let text = String::from_utf8(output.stdout).map_err(|error| {
                    format!(
                        "[DIALOG_FAILED] {label} 返回的路径不是有效 UTF-8（{error}）：请改用其它路径"
                    )
                })?;
                let path = text.trim();
                if path.is_empty() {
                    return Err(format!(
                        "[DIALOG_FAILED] {label} 报告成功但没有返回路径：请重试或直接在输入框填写路径"
                    ));
                }
                Ok(Some(path.to_string()))
            }
            // zenity / kdialog 的用户取消都是退出码 1（不是错误）。
            Some(1) => Ok(None),
            Some(code) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = stderr.trim();
                let detail = if detail.is_empty() {
                    "（无错误输出）"
                } else {
                    detail
                };
                Err(format!(
                    "[DIALOG_FAILED] {label} 失败（退出码 {code}）：{detail}"
                ))
            }
            None => Err(format!(
                "[DIALOG_FAILED] {label} 被信号终止：请重试或直接在输入框填写路径"
            )),
        }
    }

    /// 选择单个文件；用户取消 → `Ok(None)`。
    pub(super) fn pick_file(
        title: Option<&str>,
        default_path: Option<&str>,
        filters: &[NormalizedFilter],
    ) -> Result<Option<String>, String> {
        let Some((picker, program)) = detect() else {
            return Err(UNAVAILABLE_ERROR.to_string());
        };
        match picker {
            Picker::Zenity => run_picker(
                &program,
                &zenity_file_args(title, default_path, filters),
                picker.program_name(),
            ),
            Picker::Kdialog => {
                let start_dir = default_path
                    .map(str::to_string)
                    .unwrap_or_else(home_dir);
                let filter = kdialog_filter(filters);
                run_picker(
                    &program,
                    &kdialog_file_args(title, &start_dir, filter.as_deref()),
                    picker.program_name(),
                )
            }
        }
    }

    /// 选择单个目录；用户取消 → `Ok(None)`。
    pub(super) fn pick_folder(
        title: Option<&str>,
        default_path: Option<&str>,
    ) -> Result<Option<String>, String> {
        let Some((picker, program)) = detect() else {
            return Err(UNAVAILABLE_ERROR.to_string());
        };
        match picker {
            Picker::Zenity => run_picker(
                &program,
                &zenity_folder_args(title, default_path),
                picker.program_name(),
            ),
            Picker::Kdialog => run_picker(
                &program,
                &kdialog_folder_args(title, default_path),
                picker.program_name(),
            ),
        }
    }
}

/// Win32 通用对话框 FFI（`comdlg32` / `shell32` / `user32` / `ole32`；不引入 windows-rs）。
#[cfg(windows)]
mod imp {
    use core::ffi::c_void;

    use super::{
        FILE_BUFFER_CHARS, FOLDER_BUFFER_CHARS, describe_comm_dlg_error,
        utf16_null_terminated_to_string,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        /// 当前前台窗口（对话框 owner；取不到时传 NULL，对话框仍可工作但不模态）。
        fn GetForegroundWindow() -> *mut c_void;
        /// 给目录对话框回调发送 `BFFM_SETSELECTIONW`（同线程直接调用）。
        fn SendMessageW(window: *mut c_void, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        /// 通用「打开文件」对话框（`OPENFILENAMEW`）。
        fn GetOpenFileNameW(open_file_name: *mut OpenFileNameW) -> i32;
        /// 通用对话框扩展错误码；`0` = 用户取消（不是错误）。
        fn CommDlgExtendedError() -> u32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        /// 通用「选择目录」对话框（`BROWSEINFOW`），成功返回 PIDL（需 `CoTaskMemFree`）。
        fn SHBrowseForFolderW(browse_info: *mut BrowseInfoW) -> *mut c_void;
        /// PIDL → 文件系统路径（缓冲区至少 `MAX_PATH` 字符）。
        fn SHGetPathFromIDListW(pidl: *mut c_void, path: *mut u16) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        /// 释放 `SHBrowseForFolderW` 返回的 PIDL。
        fn CoTaskMemFree(memory: *mut c_void);
        /// 初始化当前线程 COM STA（`BIF_NEWDIALOGSTYLE` 依赖）。
        fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> i32;
        /// 与成功的 `CoInitializeEx` 配对（按引用计数）。
        fn CoUninitialize();
    }

    /// `OPENFILENAMEW`（`commdlg.h`；字段顺序/类型必须与 SDK 完全一致）。
    ///
    /// x64 布局（`u32`/指针/`LPARAM` 对齐）：`lStructSize` 0、`hwndOwner` 8、`lpstrFilter` 24、
    /// `lpstrFile` 48、`nMaxFile` 56、`lpstrTitle` 88、`Flags` 96、`FlagsEx` 148，尺寸 152。
    #[repr(C)]
    pub(super) struct OpenFileNameW {
        pub(super) struct_size: u32,
        pub(super) owner: *mut c_void,
        pub(super) instance: *mut c_void,
        pub(super) filter: *const u16,
        pub(super) custom_filter: *mut u16,
        pub(super) max_custom_filter: u32,
        pub(super) filter_index: u32,
        pub(super) file: *mut u16,
        pub(super) max_file: u32,
        pub(super) file_title: *mut u16,
        pub(super) max_file_title: u32,
        pub(super) initial_dir: *const u16,
        pub(super) title: *const u16,
        pub(super) flags: u32,
        pub(super) file_offset: u16,
        pub(super) file_extension: u16,
        pub(super) default_extension: *const u16,
        pub(super) custom_data: isize,
        pub(super) hook: *mut c_void,
        pub(super) template_name: *const u16,
        pub(super) reserved: *mut c_void,
        pub(super) reserved2: u32,
        pub(super) flags_ex: u32,
    }

    // 编译期布局兜底：尺寸与 SDK 不一致时 GetOpenFileNameW 只会返回 CDERR_STRUCTSIZE，
    // 这里提前在构建阶段失败（x64 为当前交付目标；x86 布局由 repr(C) 自然推导）。
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(
        core::mem::size_of::<OpenFileNameW>() == 152,
        "OPENFILENAMEW 的 x64 布局必须为 152 字节（见 commdlg.h）"
    );

    /// `BROWSEINFOW`（`shlobj.h`；x64 尺寸 64，`ulFlags` 在偏移 32、回调在 40）。
    #[repr(C)]
    pub(super) struct BrowseInfoW {
        pub(super) owner: *mut c_void,
        pub(super) root: *mut c_void,
        pub(super) display_name: *mut u16,
        pub(super) title: *const u16,
        pub(super) flags: u32,
        pub(super) callback:
            Option<unsafe extern "system" fn(*mut c_void, u32, isize, isize) -> i32>,
        pub(super) callback_param: isize,
        pub(super) image: i32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(
        core::mem::size_of::<BrowseInfoW>() == 64,
        "BROWSEINFOW 的 x64 布局必须为 64 字节（见 shlobj.h）"
    );

    /// `OFN_EXPLORER`：资源管理器风格对话框（长文件名/自定义过滤器的前提）。
    const OFN_EXPLORER: u32 = 0x0008_0000;
    /// `OFN_FILEMUSTEXIST`：只允许选择已存在的文件。
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    /// `OFN_PATHMUSTEXIST`：只允许输入已存在的路径。
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    /// `OFN_NOCHANGEDIR`：不改变调用进程的当前目录（防全局副作用）。
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    /// `BIF_RETURNONLYFSDIRS`：只返回文件系统目录（排除「我的电脑」等虚拟节点）。
    const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
    /// `BIF_USENEWUI` = `BIF_NEWDIALOGSTYLE | BIF_EDITBOX`（可调整大小 + 路径编辑框）。
    const BIF_USENEWUI: u32 = 0x0000_0050;

    /// `BFFM_INITIALIZED`：目录对话框已创建，可设置初始选中项。
    const BFFM_INITIALIZED: u32 = 1;
    /// `BFFM_SETSELECTIONW` = `WM_USER + 103`（`wParam = TRUE` 表示 `lParam` 是路径字符串）。
    const BFFM_SETSELECTIONW: u32 = 0x0400 + 103;

    /// `COINIT_APARTMENTTHREADED`（STA）。
    const COINIT_APARTMENTTHREADED: u32 = 0x0000_0002;

    /// COM STA 守卫：`BIF_NEWDIALOGSTYLE` 的目录对话框依赖当前线程 COM 初始化。
    ///
    /// `S_OK`/`S_FALSE` 都算成功并配对 `CoUninitialize`；负数（如已是 MTA 的
    /// `RPC_E_CHANGED_MODE`）不反初始化。与 `scsi/helper_process.rs` 的同名守卫语义一致。
    struct ComApartment {
        uninitialize: bool,
    }

    impl ComApartment {
        fn init() -> Self {
            // SAFETY: CoInitializeEx 只初始化当前线程的 COM 套间，不保留指针。
            let hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
            Self {
                uninitialize: hr >= 0,
            }
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.uninitialize {
                // SAFETY: 仅在 CoInitializeEx 成功（含 S_FALSE）时配对调用。
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    /// 目录对话框回调：仅处理 `BFFM_INITIALIZED`，把默认路径设为初始选中项。
    ///
    /// `data` 是调用方在 `SHBrowseForFolderW` 调用期间存活的 NUL 结尾 UTF-16 路径指针；
    /// 路径无效时资源管理器会静默忽略（不回退失败）。
    unsafe extern "system" fn browse_callback(
        window: *mut c_void,
        message: u32,
        _lparam: isize,
        data: isize,
    ) -> i32 {
        if message == BFFM_INITIALIZED && data != 0 {
            // SAFETY: data 指向调用方栈上存活的 NUL 结尾路径；SendMessageW 同步返回，
            // 不保留该指针。wParam=TRUE 表示按路径字符串（而非 PIDL）选择。
            unsafe {
                SendMessageW(window, BFFM_SETSELECTIONW, 1, data);
            }
        }
        0
    }

    /// 打开系统「打开文件」对话框（`GetOpenFileNameW`）。
    ///
    /// 参数均为 NUL 结尾 UTF-16 切片；`filter` 为 `lpstrFilter` 双 NUL 结尾串。
    /// 返回 `Ok(None)` = 用户取消；`Err` = 中文错误（含 CommDlg 扩展错误码）。
    pub(super) fn pick_file(
        title: Option<&[u16]>,
        default_path: Option<&[u16]>,
        filter: Option<&[u16]>,
    ) -> Result<Option<String>, String> {
        // 文件对话框同样可能加载 shell 位置栏（COM 代理）；STA 初始化失败不阻断（降级继续）。
        let _com = ComApartment::init();

        let mut file_buffer = vec![0u16; FILE_BUFFER_CHARS];
        if let Some(path) = default_path {
            // `wide_text` 已保证 path 以 NUL 结尾且长度 ≤ MAX_PATH_UTF16。
            if path.len() > file_buffer.len() {
                return Err(format!(
                    "[DIALOG_PATH_TOO_LONG] 默认路径超出文件对话框缓冲区上限（{} 个 UTF-16 码元）：请选择更短的路径",
                    path.len().saturating_sub(1)
                ));
            }
            file_buffer[..path.len()].copy_from_slice(path);
        }

        let mut open = OpenFileNameW {
            struct_size: core::mem::size_of::<OpenFileNameW>() as u32,
            owner: {
                // SAFETY: GetForegroundWindow 无参数，返回桌面前台窗口句柄（可为 NULL）。
                unsafe { GetForegroundWindow() }
            },
            instance: core::ptr::null_mut(),
            filter: filter.map_or(core::ptr::null(), |spec| spec.as_ptr()),
            custom_filter: core::ptr::null_mut(),
            max_custom_filter: 0,
            filter_index: if filter.is_some() {
                // 第一项为默认过滤器。
                1
            } else {
                0
            },
            file: file_buffer.as_mut_ptr(),
            max_file: file_buffer.len() as u32,
            file_title: core::ptr::null_mut(),
            max_file_title: 0,
            initial_dir: core::ptr::null(),
            title: title.map_or(core::ptr::null(), |value| value.as_ptr()),
            flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
            file_offset: 0,
            file_extension: 0,
            default_extension: core::ptr::null(),
            custom_data: 0,
            hook: core::ptr::null_mut(),
            template_name: core::ptr::null(),
            reserved: core::ptr::null_mut(),
            reserved2: 0,
            flags_ex: 0,
        };

        // SAFETY: open 的字符串指针均指向本函数栈上存活且 NUL 结尾的缓冲区；
        // file_buffer 独占可写；调用期间结构体不被移动。GetOpenFileNameW 返回后不再引用。
        let ok = unsafe { GetOpenFileNameW(&mut open) };
        if ok == 0 {
            // SAFETY: 仅在调用失败后读取；CommDlgExtendedError 无参数。
            let extended = unsafe { CommDlgExtendedError() };
            if extended == 0 {
                // 用户取消：`CommDlgExtendedError()` 返回 0 是文档定义的「无错误」。
                return Ok(None);
            }
            return Err(describe_comm_dlg_error(extended));
        }
        utf16_null_terminated_to_string(&file_buffer, "所选文件路径").map(Some)
    }

    /// 打开系统「选择目录」对话框（`SHBrowseForFolderW`）。
    ///
    /// 取消（返回 NULL）→ `Ok(None)`；成功时 PIDL 转文件系统路径并 `CoTaskMemFree`。
    pub(super) fn pick_folder(
        title: Option<&[u16]>,
        default_path: Option<&[u16]>,
    ) -> Result<Option<String>, String> {
        let _com = ComApartment::init();
        let mut display_name = vec![0u16; FOLDER_BUFFER_CHARS];

        let mut browse = BrowseInfoW {
            owner: {
                // SAFETY: GetForegroundWindow 无参数。
                unsafe { GetForegroundWindow() }
            },
            root: core::ptr::null_mut(),
            display_name: display_name.as_mut_ptr(),
            title: title.map_or(core::ptr::null(), |value| value.as_ptr()),
            flags: BIF_RETURNONLYFSDIRS | BIF_USENEWUI,
            callback: if default_path.is_some() {
                Some(browse_callback)
            } else {
                None
            },
            callback_param: default_path.map_or(0, |value| value.as_ptr() as isize),
            image: 0,
        };

        // SAFETY: browse 的指针均指向本函数栈上存活且 NUL 结尾的缓冲区；调用期间不移
        // 动。返回 PIDL 由 shell 通过 CoTaskMemAlloc 分配，所有权归本函数。
        let pidl = unsafe { SHBrowseForFolderW(&mut browse) };
        if pidl.is_null() {
            // 文档语义：用户取消返回 NULL；本对话框无独立错误码。
            return Ok(None);
        }
        // SAFETY: display_name 独占且足够大（≥ MAX_PATH）；pidl 有效且归本函数所有。
        let converted = unsafe { SHGetPathFromIDListW(pidl, display_name.as_mut_ptr()) };
        // SAFETY: pidl 由 SHBrowseForFolderW/CoTaskMemAlloc 分配，只释放一次。
        unsafe { CoTaskMemFree(pidl) };
        if converted == 0 {
            return Err(
                "[DIALOG_PATH_TOO_LONG] 无法把所选目录转换为文件系统路径（可能是虚拟目录或路径超过系统 MAX_PATH 上限）：请选择本地磁盘上的较短路径"
                    .to_string(),
            );
        }
        utf16_null_terminated_to_string(&display_name, "所选目录路径").map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用 NUL 结尾 UTF-16。
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ── FFI 结构体布局（与 Windows SDK 对齐；错位会让 GetOpenFileNameW 返回
    //    CDERR_STRUCTSIZE 或更糟地写坏栈）────────────────────────────────────

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn open_file_name_w_layout_matches_windows_sdk() {
        use std::mem::{offset_of, size_of};

        use super::imp::OpenFileNameW;

        assert_eq!(size_of::<OpenFileNameW>(), 152, "OPENFILENAMEW 的 x64 尺寸");
        assert_eq!(offset_of!(OpenFileNameW, struct_size), 0);
        assert_eq!(offset_of!(OpenFileNameW, owner), 8);
        assert_eq!(offset_of!(OpenFileNameW, instance), 16);
        assert_eq!(offset_of!(OpenFileNameW, filter), 24);
        assert_eq!(offset_of!(OpenFileNameW, custom_filter), 32);
        assert_eq!(offset_of!(OpenFileNameW, max_custom_filter), 40);
        assert_eq!(offset_of!(OpenFileNameW, filter_index), 44);
        assert_eq!(offset_of!(OpenFileNameW, file), 48);
        assert_eq!(offset_of!(OpenFileNameW, max_file), 56);
        assert_eq!(offset_of!(OpenFileNameW, file_title), 64);
        assert_eq!(offset_of!(OpenFileNameW, max_file_title), 72);
        assert_eq!(offset_of!(OpenFileNameW, initial_dir), 80);
        assert_eq!(offset_of!(OpenFileNameW, title), 88);
        assert_eq!(offset_of!(OpenFileNameW, flags), 96);
        assert_eq!(offset_of!(OpenFileNameW, file_offset), 100);
        assert_eq!(offset_of!(OpenFileNameW, file_extension), 102);
        assert_eq!(offset_of!(OpenFileNameW, default_extension), 104);
        assert_eq!(offset_of!(OpenFileNameW, custom_data), 112);
        assert_eq!(offset_of!(OpenFileNameW, hook), 120);
        assert_eq!(offset_of!(OpenFileNameW, template_name), 128);
        assert_eq!(offset_of!(OpenFileNameW, reserved), 136);
        assert_eq!(offset_of!(OpenFileNameW, reserved2), 144);
        assert_eq!(offset_of!(OpenFileNameW, flags_ex), 148);
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn browse_info_w_layout_matches_windows_sdk() {
        use std::mem::{offset_of, size_of};

        use super::imp::BrowseInfoW;

        assert_eq!(size_of::<BrowseInfoW>(), 64, "BROWSEINFOW 的 x64 尺寸");
        assert_eq!(offset_of!(BrowseInfoW, owner), 0);
        assert_eq!(offset_of!(BrowseInfoW, root), 8);
        assert_eq!(offset_of!(BrowseInfoW, display_name), 16);
        assert_eq!(offset_of!(BrowseInfoW, title), 24);
        assert_eq!(offset_of!(BrowseInfoW, flags), 32);
        assert_eq!(offset_of!(BrowseInfoW, callback), 40);
        assert_eq!(offset_of!(BrowseInfoW, callback_param), 48);
        assert_eq!(offset_of!(BrowseInfoW, image), 56);
    }

    // ── 过滤器归一化 / lpstrFilter 构造 ──────────────────────────────────────

    #[test]
    fn filters_are_normalized_to_windows_patterns() {
        let filters = vec![
            DialogFilter {
                name: "视频文件".to_string(),
                extensions: vec![
                    "mkv".to_string(),
                    "*.mp4".to_string(),
                    ".m2ts".to_string(),
                    "  ".to_string(),
                ],
            },
            DialogFilter {
                name: "所有文件".to_string(),
                extensions: Vec::new(),
            },
        ];
        let normalized = normalize_filters(Some(&filters)).expect("合法过滤器");
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].name, "视频文件");
        assert_eq!(normalized[0].patterns, "*.mkv;*.mp4;*.m2ts");
        assert_eq!(normalized[1].patterns, "*.*", "空扩展名列表 = 不过滤");
        assert_eq!(normalize_filters(None).expect("无过滤器"), Vec::new());
        assert_eq!(
            normalize_filters(Some(&[])).expect("空过滤器列表"),
            Vec::new()
        );
    }

    #[test]
    fn filter_spec_is_double_nul_terminated() {
        let filters = vec![
            DialogFilter {
                name: "视频文件".to_string(),
                extensions: vec!["mkv".to_string(), "mp4".to_string()],
            },
            DialogFilter {
                name: "所有文件".to_string(),
                extensions: Vec::new(),
            },
        ];
        let normalized = normalize_filters(Some(&filters)).expect("合法过滤器");
        let spec = build_filter_spec(&normalized)
            .expect("过滤器串长度合法")
            .expect("有过滤器时必须返回 lpstrFilter 串");
        // 期望：name\0pattern\0name\0pattern\0\0（最后一个空串 = 双 NUL 结尾）。
        let expected: Vec<u16> = "视频文件\0*.mkv;*.mp4\0所有文件\0*.*\0\0"
            .encode_utf16()
            .collect();
        assert_eq!(spec, expected);
        assert_eq!(spec.last(), Some(&0), "必须以 NUL 结尾");
        assert_eq!(spec[spec.len() - 2], 0, "必须是双 NUL 结尾");
        assert!(build_filter_spec(&[]).expect("无过滤器").is_none());
    }

    #[test]
    fn extension_patterns_handle_wildcards_and_empty_values() {
        assert_eq!(
            normalize_extension("mkv", 0).expect("合法"),
            Some("*.mkv".to_string())
        );
        assert_eq!(
            normalize_extension("*.tar.gz", 0).expect("合法"),
            Some("*.tar.gz".to_string())
        );
        assert_eq!(
            normalize_extension("*", 0).expect("合法"),
            Some("*.*".to_string())
        );
        assert_eq!(normalize_extension("", 0).expect("空值"), None);
        assert_eq!(normalize_extension(".", 0).expect("仅点"), None);
    }

    #[test]
    fn invalid_filters_are_rejected_with_chinese_codes() {
        // 空 name。
        let error = normalize_filters(Some(&[DialogFilter {
            name: "  ".to_string(),
            extensions: vec!["mkv".to_string()],
        }]))
        .expect_err("空 name 必须被拒绝");
        assert!(error.starts_with("[DIALOG_INVALID_OPTIONS]"), "{error}");
        assert!(error.contains("name"), "{error}");

        // 扩展名含分号/路径分隔符（会破坏 Win32 模式串或把文件名当路径）。
        for bad in ["mkv;exe", "a/b", "a\\b", "a\0b"] {
            let error = normalize_filters(Some(&[DialogFilter {
                name: "视频".to_string(),
                extensions: vec![bad.to_string()],
            }]))
            .expect_err("非法扩展名必须被拒绝");
            assert!(error.starts_with("[DIALOG_INVALID_OPTIONS]"), "{error}");
        }

        // 过滤器数量 / 单过滤器扩展名数量上限。
        let too_many_filters = vec![
            DialogFilter {
                name: "视频".to_string(),
                extensions: vec!["mkv".to_string()],
            };
            MAX_FILTERS + 1
        ];
        let error = normalize_filters(Some(&too_many_filters)).expect_err("过滤器过多必须被拒绝");
        assert!(error.contains("过多"), "{error}");

        let too_many_extensions = vec![DialogFilter {
            name: "视频".to_string(),
            extensions: vec!["mkv".to_string(); MAX_EXTENSIONS_PER_FILTER + 1],
        }];
        let error =
            normalize_filters(Some(&too_many_extensions)).expect_err("扩展名过多必须被拒绝");
        assert!(error.contains("过多"), "{error}");
    }

    #[test]
    fn oversized_filter_spec_is_rejected_instead_of_truncated() {
        // 绕过 normalize 直接构造超长归一化过滤器，验证 build_filter_spec 的总长上限。
        let filters = vec![
            NormalizedFilter {
                name: "x".repeat(1024),
                patterns: "*.mkv".to_string(),
            };
            MAX_FILTERS
        ];
        let error = build_filter_spec(&filters).expect_err("超长过滤器串必须报错");
        assert!(error.starts_with("[DIALOG_INVALID_OPTIONS]"), "{error}");
        assert!(error.contains("上限"), "{error}");
    }

    // ── 文本/路径校验（UTF-16 安全、NUL 结尾、上限）────────────────────────

    #[test]
    fn wide_text_appends_nul_and_handles_blank_inputs() {
        assert_eq!(wide_text(None, "标题", 1024).expect("None"), None);
        assert_eq!(wide_text(Some("  \t "), "标题", 1024).expect("空白"), None);
        let title_wide = wide_text(Some("  选择文件  "), "标题", 1024)
            .expect("合法标题")
            .expect("非空");
        assert_eq!(title_wide, wide("选择文件"), "标题去除首尾空白并 NUL 结尾");
        // 非 ASCII（含代理对字符）按 UTF-16 码元正确编码。
        let emoji = wide_text(Some("🎬目录"), "标题", 1024)
            .expect("合法")
            .expect("非空");
        assert_eq!(emoji[..2], [0xD83C, 0xDFAC], "代理对按 UTF-16 原样编码");
        assert_eq!(emoji.last(), Some(&0));
    }

    #[test]
    fn wide_text_rejects_embedded_nul_and_oversized_values() {
        let error = wide_text(Some("a\0b"), "标题", 1024).expect_err("内嵌 NUL 必须被拒绝");
        assert!(error.starts_with("[DIALOG_INVALID_OPTIONS]"), "{error}");
        assert!(error.contains("NUL"), "{error}");

        let too_long = "a".repeat(MAX_TITLE_UTF16 + 1);
        let error = wide_text(Some(&too_long), "标题", MAX_TITLE_UTF16).expect_err("超长标题");
        assert!(error.contains("过长"), "{error}");

        // 路径上限：32767 码元允许，32768 拒绝（Win32 路径上限）。
        let allowed = "a".repeat(MAX_PATH_UTF16);
        assert!(wide_text(Some(&allowed), "默认路径", MAX_PATH_UTF16).is_ok());
        let rejected = "a".repeat(MAX_PATH_UTF16 + 1);
        let error = wide_text(Some(&rejected), "默认路径", MAX_PATH_UTF16).expect_err("超长路径");
        assert!(error.contains("过长"), "{error}");
    }

    #[test]
    fn utf16_result_requires_nul_termination_and_valid_surrogates() {
        let path = wide(r"C:\Movies\a.mkv");
        assert_eq!(
            utf16_null_terminated_to_string(&path, "所选文件路径").expect("合法路径"),
            r"C:\Movies\a.mkv"
        );

        // 无 NUL 结尾 = 超出缓冲区（不静默截断）。
        let no_nul = r"C:\Movies".encode_utf16().collect::<Vec<u16>>();
        let error = utf16_null_terminated_to_string(&no_nul, "所选文件路径").expect_err("无 NUL");
        assert!(error.starts_with("[DIALOG_PATH_TOO_LONG]"), "{error}");

        // 空路径：对话框成功但内容为空（异常）。
        let error = utf16_null_terminated_to_string(&[0], "所选目录路径").expect_err("空路径");
        assert!(error.starts_with("[DIALOG_FAILED]"), "{error}");

        // 孤立 UTF-16 代理项：无法无损转 UTF-8 → 报错而不是产出错误路径。
        let error = utf16_null_terminated_to_string(&[0xD800, 0], "所选文件路径")
            .expect_err("孤立代理项不能静默替换");
        assert!(error.starts_with("[DIALOG_FAILED]"), "{error}");
        assert!(error.contains("UTF-8"), "{error}");
    }

    // ── CommDlg 扩展错误 → 中文可读错误 ─────────────────────────────────────

    #[test]
    fn comm_dlg_errors_map_to_chinese_actionable_messages() {
        let invalid_name = describe_comm_dlg_error(0x3002);
        assert!(
            invalid_name.starts_with("[DIALOG_INVALID_FILENAME]"),
            "{invalid_name}"
        );
        assert!(invalid_name.contains("默认"), "{invalid_name}");
        assert!(
            invalid_name.contains("0x3002"),
            "必须保留原始错误码：{invalid_name}"
        );

        let too_small = describe_comm_dlg_error(0x3003);
        assert!(
            too_small.starts_with("[DIALOG_PATH_TOO_LONG]"),
            "{too_small}"
        );

        let struct_size = describe_comm_dlg_error(0x0001);
        assert!(struct_size.starts_with("[DIALOG_FAILED]"), "{struct_size}");
        assert!(struct_size.contains("结构尺寸"), "{struct_size}");

        let unknown = describe_comm_dlg_error(0x7777);
        assert!(unknown.starts_with("[DIALOG_FAILED]"), "{unknown}");
        assert!(unknown.contains("0x7777"), "{unknown}");
        assert!(unknown.contains("未知"), "{unknown}");
    }

    // ── Tauri invoke 契约：camelCase 参数（不得静默丢字段）─────────────────

    #[test]
    fn options_deserialize_from_camel_case_invoke_payload() {
        let options: PickFileOptions = serde_json::from_value(serde_json::json!({
            "title": "选择视频文件",
            "defaultPath": "C:\\Movies",
            "filters": [
                { "name": "视频文件", "extensions": ["mkv", "mp4"] }
            ]
        }))
        .expect("camelCase options 必须能反序列化");
        assert_eq!(options.title.as_deref(), Some("选择视频文件"));
        assert_eq!(options.default_path.as_deref(), Some("C:\\Movies"));
        let filters = options.filters.expect("filters");
        assert_eq!(filters[0].name, "视频文件");
        assert_eq!(filters[0].extensions, vec!["mkv", "mp4"]);

        // 全部字段可省略（前端 `dialogPickFile()` 不传 options 时后端也能处理）。
        let empty: PickFileOptions =
            serde_json::from_value(serde_json::json!({})).expect("空对象必须可反序列化");
        assert_eq!(empty, PickFileOptions::default());

        let folder: PickFolderOptions = serde_json::from_value(serde_json::json!({
            "title": "选择输出目录",
            "defaultPath": "D:\\Rips"
        }))
        .expect("camelCase folder options");
        assert_eq!(folder.default_path.as_deref(), Some("D:\\Rips"));
    }

    // ── Unix（zenity / kdialog）argv 构造：纯逻辑，Windows 上也跑，绝不启动真实对话框 ──

    /// `Vec<String>` 期望值构造（避免 `Vec<String> == Vec<&str>` 的推断歧义）。
    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn unix_zenity_argv_builders_match_cli_contract() {
        use super::unix_dialog::{zenity_file_args, zenity_folder_args};

        let filters = normalize_filters(Some(&[
            DialogFilter {
                name: "视频文件".to_string(),
                extensions: vec!["mkv".to_string(), "*.mp4".to_string()],
            },
            DialogFilter {
                name: "所有文件".to_string(),
                extensions: Vec::new(),
            },
        ]))
        .expect("合法过滤器");
        assert_eq!(
            zenity_file_args(Some("选择文件"), Some("/home/me/Movies"), &filters),
            strings(&[
                "--file-selection",
                "--title=选择文件",
                "--filename=/home/me/Movies",
                "--file-filter=视频文件 | *.mkv *.mp4",
                // `*.*`（Windows「所有文件」）在 Unix glob 里要把 `*.*` 归一成 `*`。
                "--file-filter=所有文件 | *",
            ])
        );
        // 无标题/默认路径/过滤器：只保留 --file-selection。
        assert_eq!(
            zenity_file_args(None, None, &[]),
            strings(&["--file-selection"])
        );
        assert_eq!(
            zenity_folder_args(Some("选择目录"), Some("/home/me")),
            strings(&[
                "--file-selection",
                "--directory",
                "--title=选择目录",
                "--filename=/home/me",
            ])
        );
        assert_eq!(
            zenity_folder_args(None, None),
            strings(&["--file-selection", "--directory"])
        );
    }

    #[test]
    fn unix_kdialog_argv_builders_match_cli_contract() {
        use super::unix_dialog::{kdialog_file_args, kdialog_filter, kdialog_folder_args};

        let filters = normalize_filters(Some(&[
            DialogFilter {
                name: "视频文件".to_string(),
                extensions: vec!["mkv".to_string(), "mp4".to_string()],
            },
            DialogFilter {
                name: "所有文件".to_string(),
                extensions: Vec::new(),
            },
        ]))
        .expect("合法过滤器");
        // kdialog 只接受模式并集（无显示名）：两个过滤器合并、`*.*` 归一为 `*`。
        let filter = kdialog_filter(&filters).expect("有过滤器时必须产出模式串");
        assert_eq!(filter, "*.mkv *.mp4 *");
        assert_eq!(
            kdialog_file_args(Some("选择文件"), "/home/me", Some(&filter)),
            strings(&[
                "--getopenfilename",
                "/home/me",
                "*.mkv *.mp4 *",
                "--title",
                "选择文件",
            ])
        );
        // startDir 必须始终存在（否则 filter 会被 kdialog 当成起始目录）。
        assert_eq!(
            kdialog_file_args(None, "/home/me", None),
            strings(&["--getopenfilename", "/home/me"])
        );
        assert_eq!(kdialog_filter(&[]), None);
        assert_eq!(
            kdialog_folder_args(Some("选择目录"), Some("/home/me")),
            strings(&[
                "--getexistingdirectory",
                "/home/me",
                "--title",
                "选择目录",
            ])
        );
        assert_eq!(
            kdialog_folder_args(None, None),
            strings(&["--getexistingdirectory"])
        );
    }

    #[test]
    fn unix_dialog_detection_prefers_zenity_then_kdialog() {
        use super::unix_dialog::{Picker, detect_from_dirs};
        use crate::test_support::TempDir;

        let root = TempDir::new("dialog-detect");
        let bin = root.mkdir("bin");
        assert_eq!(detect_from_dirs(&[root.path().join("missing")]), None);
        std::fs::write(bin.join("kdialog"), b"stub").unwrap();
        assert_eq!(
            detect_from_dirs(&[bin.clone()]).map(|(picker, _)| picker),
            Some(Picker::Kdialog)
        );
        std::fs::write(bin.join("zenity"), b"stub").unwrap();
        assert_eq!(
            detect_from_dirs(&[bin]).map(|(picker, _)| picker),
            Some(Picker::Zenity),
            "zenity 优先于 kdialog"
        );
    }

    #[test]
    fn unavailable_error_is_actionable_chinese_message() {
        assert!(UNAVAILABLE_ERROR.starts_with("[DIALOG_UNAVAILABLE]"));
        assert!(UNAVAILABLE_ERROR.contains("未找到系统文件选择器"));
        assert!(UNAVAILABLE_ERROR.contains("zenity"));
        assert!(UNAVAILABLE_ERROR.contains("kdialog"));
        assert!(UNAVAILABLE_ERROR.contains("输入框"));
    }

    /// 非 Windows：目录列表为空时探测必然失败（不依赖宿主是否装了 zenity/kdialog，
    /// 也绝不启动真实对话框）。
    #[cfg(not(windows))]
    #[test]
    fn unix_dialog_without_picker_reports_actionable_error() {
        assert!(super::unix_dialog::detect_from_dirs(&[]).is_none());
        assert_eq!(
            UNAVAILABLE_ERROR,
            "[DIALOG_UNAVAILABLE] 未找到系统文件选择器（请安装 zenity 或 kdialog，或直接在输入框填写路径）"
        );
    }
}
