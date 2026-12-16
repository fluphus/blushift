//! R130：MakeMKV CLI **驱动器详情**（`makemkvcon f -l` + `f -d <drive> --info`）。
//!
//! 目标：把 MakeMKV CLI **实际可得**的 LibreDrive / SDF 字段接到 UI，缺项如实标注。
//! 真机实测（PIONEER BD-RW BDR-211M，F:；`f --info` stdout 900 字符）：
//!
//! ```text
//! SDF.bin version: 0x00A6
//! Drive Tool SDF present
//! Drive Specific SDF present
//! [Drive Specific SDF] Embedded Info Strings:
//! 8000:LibreDrive Information
//! 8013:Status
//! 8105:Enabled
//! 8001:Drive platform
//! :RS8801
//! ...
//! 8005:DVD all regions / 8100:Yes
//! 8006:BD raw data read / 8100:Yes
//! 8007:BD raw metadata read / 8100:Yes
//! 8009:Unrestricted read speed / 8100:Yes
//! ```
//!
//! `--info` 是**分段多行键值**格式（与 `deps/sdf.rs` 解析的 `sdftool.exe --info` 同源）：
//! - `80xx:<字段名>` 行后跟值行（`:值` 或 `81xx:值`）；
//! - `[Drive Specific SDF]` 的信息段是**固件/能力模板**（8001/8002/8003/8005/8006/8007/8009）；
//! - `[Identification SDF]` 的 `8013:Status` 才是光驱**实际** LibreDrive 状态，
//!   `[Drive Specific SDF]` 的同名状态只是启用模板；两者分开返回，**绝不互相冒充**；
//! - `[Drive Specific SDF] Embedded Status Message:` 的 `8099:` 是状态消息模板，后续
//!   `:值` 行是 `%1/%2` 参数（真机 `Using LibreDrive mode (v%1 id=%2)` + `02.1` + 哈希）。
//!
//! **CLI 未暴露**（MakeMKV GUI 内部；UI 由命令层如实列出）：Highest AACS version、
//! Bus encryption flags、固件日期、光盘层数、AACS/BD+ 保护版本。
//!
//! 安全边界：本模块**不直接 spawn**；生产执行由命令层注入 `RealRawSpawner`
//! （复用 `f` 单槽位 / Job Object / 超时 / kill），单测使用脚本化 fake + 虚拟时钟，
//! 不访问光驱、不运行真实 makemkvcon。

use std::fmt;

use crate::deps::sdf::{SdfDrive, parse_sdftool_list};
use crate::makemkv::cli::{
    CliInvocation, FirmwareAction, FirmwareOptions, RawCommandRun, RawLimits, RawOutcome,
    RawProcessSpawner, build_firmware_invocation, normalize_firmware_drive,
};
use crate::makemkv::runner::{CancelFlag, Clock};

/// 驱动器详情每条 `f` 命令的默认超时（`--info` 真机约 1s；20s 留足响应但不会长期占槽位）。
pub const DEFAULT_DRIVE_DETAILS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 错误码（与 `makeMKV` CLI 既有错误码命名一致；命令层原样透传 `[CODE] 说明`）。
pub const TIMEOUT_CODE: &str = "MAKEMKV_TIMEOUT";
/// 用户/退出取消。
pub const CANCELLED_CODE: &str = "MAKEMKV_CANCELLED";
/// 启动失败（MakeMKV 缺失/权限/安全软件）。
pub const SPAWN_FAILED_CODE: &str = "MAKEMKV_SPAWN_FAILED";
/// `f -l` 非 0 退出且没有解析到任何驱动器。
pub const EXIT_FAILED_CODE: &str = "MAKEMKV_EXIT_FAILED";
/// 请求的驱动器不在 `f -l` 列表中（或列表为空）。
pub const DRIVE_NOT_FOUND_CODE: &str = "MAKEMKV_DRIVE_NOT_FOUND";

/// 一次驱动器详情执行的失败（`message` 已是可直接展示的 `[CODE] 中文说明`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveDetailsFailure {
    /// 完整错误文本（`[CODE] ...`）。
    pub message: String,
}

impl DriveDetailsFailure {
    /// 构造 `[CODE] 说明`。
    pub fn new(code: &'static str, message: impl AsRef<str>) -> Self {
        Self {
            message: format!("[{code}] {}", message.as_ref()),
        }
    }

    /// 仅用于测试/日志的稳定错误码（`MAKEMKV_*`；无方括号）。
    pub fn code(&self) -> Option<&str> {
        let rest = self.message.strip_prefix('[')?;
        rest.split_once(']').map(|(code, _)| code)
    }
}

impl fmt::Display for DriveDetailsFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// 一次驱动器详情执行的原始结果（命令层映射为 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveDetailsRun {
    /// 请求的驱动器（归一化后，如 `F:`；未请求为 `None`）。
    pub selected_drive: Option<String>,
    /// `f -l` 解析出的驱动器（按输出顺序；空 = 未检测到）。
    pub drives: Vec<SdfDrive>,
    /// `f -l` 原样捕获结果。
    pub list: RawCommandRun,
    /// `f -d <drive> --info` 原样捕获结果（未请求驱动器为 `None`）。
    pub info: Option<RawCommandRun>,
    /// `--info` 解析结果（未请求驱动器或输出为空时仍返回默认结构）。
    pub parsed: Option<SdfInfo>,
}

/// 一个解析出的 SDF 字段（含未知 code，便于诊断/不丢信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdfField {
    /// 段标识：`driveSpecific` / `identification`。
    pub section: &'static str,
    /// SDF 字段 code（如 8001）。
    pub code: u32,
    /// 字段名（如 `Drive platform`）。
    pub name: String,
    /// 字段值（原样；可能带空格/Unicode）。
    pub value: String,
}

/// `f -d <drive> --info` 的解析结果（**全为可选**：输出格式随 MakeMKV/SDF 版本变化，
/// 缺失字段如实保持 `None`，不猜测、不互相回退）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdfInfo {
    /// `SDF.bin version: 0x00A6` 的版本串。
    pub sdf_bin_version: Option<String>,
    /// 输出是否声明 `Drive Tool SDF present`。
    pub drive_tool_sdf_present: bool,
    /// 输出是否声明 `Drive Specific SDF present`。
    pub drive_specific_sdf_present: bool,
    /// 输出是否声明 `Identification SDF present`。
    pub identification_sdf_present: bool,
    /// `[Drive Specific SDF]` 信息段是否包含 `8000:LibreDrive Information`。
    pub libredrive_info_present: bool,
    /// `[Identification SDF]` 的 `8013:Status`（**光驱实际** LibreDrive 状态原文）。
    pub actual_status: Option<String>,
    /// `[Drive Specific SDF]` 的 `8013:Status`（启用后的 SDF 模板状态，仅供诊断）。
    pub template_status: Option<String>,
    /// `8001:Drive platform`（如 `RS8801`）。
    pub platform: Option<String>,
    /// `8015:Firmware name`（如 `PIONEER  BDR-211`）。
    pub firmware_name: Option<String>,
    /// `8002:Firmware type`（如 `Original (unpatched)`）。
    pub firmware_type: Option<String>,
    /// `8003:Firmware version`（如 `1.53/ID60`）。
    pub firmware_version: Option<String>,
    /// `8005:DVD all regions`（`Yes`/`No`；其它文本保持 `None`）。
    pub dvd_all_regions: Option<bool>,
    /// `8006:BD raw data read`。
    pub bd_raw_data_read: Option<bool>,
    /// `8007:BD raw metadata read`。
    pub bd_raw_metadata_read: Option<bool>,
    /// `8009:Unrestricted read speed`。
    pub unrestricted_read_speed: Option<bool>,
    /// `[Drive Specific SDF] Embedded Status Message:` 的 `8099` 模板原文。
    pub status_message: Option<String>,
    /// 状态消息模板的参数（真机 `02.1`、`326AC8980CA3`）。
    pub status_message_args: Vec<String>,
    /// `[Identification SDF] Drive autodetect string:` 原文。
    pub autodetect_string: Option<String>,
    /// 所有解析出的信息段字段（含未知 code；不包含状态消息/自动识别串）。
    pub fields: Vec<SdfField>,
}

impl SdfInfo {
    fn push_field(&mut self, section: &'static str, code: u32, name: String, value: String) {
        self.fields.push(SdfField {
            section,
            code,
            name,
            value,
        });
    }
}

/// `f -l` 的 argv：固定 `makemkvcon f -l`（不访问盘片数据；会枚举光驱）。
pub fn build_drive_list_invocation(program: &str) -> Result<CliInvocation, DriveDetailsFailure> {
    build_firmware_invocation(
        program,
        &FirmwareOptions {
            drive: None,
            no_drive: false,
            action: FirmwareAction::List,
            input_files: Vec::new(),
            output_dir: None,
            verbose: false,
            all_yes: false,
            extra_args: Vec::new(),
        },
    )
    .map_err(invalid_argument_failure)
}

/// 选中驱动器的 `f -d <drive> --info` argv（盘符归一化 `F`/`F:` → `-d F:`）。
pub fn build_drive_info_invocation(
    program: &str,
    drive: &str,
) -> Result<CliInvocation, DriveDetailsFailure> {
    build_firmware_invocation(
        program,
        &FirmwareOptions {
            drive: Some(drive.to_string()),
            no_drive: false,
            action: FirmwareAction::Info,
            input_files: Vec::new(),
            output_dir: None,
            verbose: false,
            all_yes: false,
            extra_args: Vec::new(),
        },
    )
    .map_err(invalid_argument_failure)
}

/// 去掉既有 `[CODE] ` 前缀，避免二次包裹形成 `[CODE] [CODE] ...`。
fn strip_error_code(message: &str) -> &str {
    let Some(rest) = message.strip_prefix('[') else {
        return message;
    };
    match rest.split_once("] ") {
        Some((_, body)) => body,
        None => message,
    }
}

/// `[MAKEMKV_INVALID_ARGUMENT]` 失败（去重前缀后统一包裹）。
fn invalid_argument_failure(error: impl AsRef<str>) -> DriveDetailsFailure {
    DriveDetailsFailure::new("MAKEMKV_INVALID_ARGUMENT", strip_error_code(error.as_ref()))
}

/// 解析 `f -l` 输出为驱动器列表（复用与隐藏 `list` 无关的 sdftool 列表解析器格式）。
///
/// 真实格式（PIONEER F:；UTF-8/UTF-16LE BOM 均可）：
/// ```text
/// Found 1 drives(s)
/// 00: \Device\CdRom0, \Device\CdRom0, F:
///   PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001
/// ```
pub fn parse_drive_list(output: &str) -> Vec<SdfDrive> {
    parse_sdftool_list(output)
}

/// 执行 `f -l` +（可选）`f -d <drive> --info` 的只读查询。
///
/// - `drive = None`：只列驱动器（不执行 `--info`）；
/// - `drive = Some(...)`：先 `f -l` 校验/获取设备信息，再执行 `--info`；
/// - `f -l` 超时/取消/非 0 且无列表 → 返回 [`DriveDetailsFailure`]；
/// - `--info` 超时/取消**不报错**（保留已捕获输出，`RawCommandRun.outcome` 判别并由 UI 展示）。
pub fn run_drive_details(
    program: &str,
    drive: Option<&str>,
    spawner: &dyn RawProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    limits: &RawLimits,
) -> Result<DriveDetailsRun, DriveDetailsFailure> {
    let list_invocation = build_drive_list_invocation(program)?;
    let list = run_captured(&list_invocation, spawner, clock, cancel, limits, "f -l")?;
    let drives = parse_drive_list(&list.stdout);
    if list.outcome == RawOutcome::TimedOut {
        return Err(DriveDetailsFailure::new(
            TIMEOUT_CODE,
            format!(
                "f -l 超过 {}s 未完成（makemkvcon 已被 kill；已捕获输出：{}）",
                limits.timeout.unwrap_or_default().as_secs(),
                run_output_tail(&list, 4)
            ),
        ));
    }
    if list.outcome == RawOutcome::Cancelled {
        return Err(DriveDetailsFailure::new(CANCELLED_CODE, "f -l 已取消"));
    }
    if list.exit_code != Some(0) && drives.is_empty() {
        return Err(DriveDetailsFailure::new(
            EXIT_FAILED_CODE,
            format!(
                "makemkvcon f -l 退出码 {}，未解析到任何驱动器；输出尾部：{}",
                list.exit_code
                    .map_or_else(|| "未知".to_string(), |code| code.to_string()),
                run_output_tail(&list, 4)
            ),
        ));
    }

    let Some(requested) = drive.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(DriveDetailsRun {
            selected_drive: None,
            drives,
            list,
            info: None,
            parsed: None,
        });
    };
    let selected_drive = normalize_firmware_drive(requested)
        .map_err(|error| DriveDetailsFailure::new("MAKEMKV_INVALID_ARGUMENT", error))?;
    if drives.is_empty() {
        return Err(DriveDetailsFailure::new(
            DRIVE_NOT_FOUND_CODE,
            format!(
                "f -l 未列出任何驱动器，无法读取 {selected_drive} 的详情（退出码 {}；输出尾部：{}）",
                list.exit_code
                    .map_or_else(|| "未知".to_string(), |code| code.to_string()),
                run_output_tail(&list, 4)
            ),
        ));
    }
    if !requested_drive_matches(&drives, &selected_drive) {
        return Err(DriveDetailsFailure::new(
            DRIVE_NOT_FOUND_CODE,
            format!(
                "f -l 未列出驱动器 {selected_drive}；当前可用：{}（f -l 只列出 MakeMKV 认为可访问的驱动器，\
                 该光驱可能不支持 SDF/LibreDrive）；输出尾部：{}",
                drive_labels(&drives),
                run_output_tail(&list, 4)
            ),
        ));
    }

    let info_invocation = build_drive_info_invocation(program, &selected_drive)?;
    let info = run_captured(&info_invocation, spawner, clock, cancel, limits, "f --info")?;
    let parsed = parse_sdf_info(&info.stdout);
    Ok(DriveDetailsRun {
        selected_drive: Some(selected_drive),
        drives,
        list,
        info: Some(info),
        parsed: Some(parsed),
    })
}

fn run_captured(
    invocation: &CliInvocation,
    spawner: &dyn RawProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    limits: &RawLimits,
    label: &str,
) -> Result<RawCommandRun, DriveDetailsFailure> {
    crate::makemkv::cli::run_raw_command(invocation, spawner, clock, cancel, limits, &mut |_, _| {})
        .map_err(|failure| {
            DriveDetailsFailure::new(
                SPAWN_FAILED_CODE,
                format!("启动 {label} 失败：{}", failure.message),
            )
        })
}

/// 请求的驱动器是否在 `f -l` 列表中（盘符/设备路径两种匹配；不猜）。
pub fn requested_drive_matches(drives: &[SdfDrive], selected: &str) -> bool {
    let wanted_letter = normalized_drive_letter(selected);
    if let Some(letter) = wanted_letter {
        return drives
            .iter()
            .any(|drive| drive.drive_letter == Some(letter));
    }
    drives.iter().any(|drive| {
        drive.device_path.eq_ignore_ascii_case(selected)
            || drive.raw_id.eq_ignore_ascii_case(selected)
    })
}

/// 归一化值是否形如单个盘符 `F:`（其它设备路径返回 `None`）。
fn normalized_drive_letter(selected: &str) -> Option<char> {
    let bytes = selected.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase() as char)
    } else {
        None
    }
}

/// 可用驱动器的人类可读标签（错误文案/UI 共用；缺失身份字段不补造）。
pub fn drive_labels(drives: &[SdfDrive]) -> String {
    if drives.is_empty() {
        return "（无）".to_string();
    }
    drives
        .iter()
        .map(|drive| {
            let head = match drive.drive_letter {
                Some(letter) => format!("{letter}:"),
                None => drive.device_path.clone(),
            };
            match &drive.identity {
                Some(identity) => format!("{head}（{}）", identity.display_name()),
                None => head,
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// 合并 stdout+stderr 后取末尾若干非空行（错误文案用；f -l 的错误常在 stderr）。
fn run_output_tail(run: &RawCommandRun, lines: usize) -> String {
    let mut merged = run.stdout.clone();
    if !run.stderr.is_empty() {
        if !merged.is_empty() && !merged.ends_with('\n') {
            merged.push('\n');
        }
        merged.push_str(&run.stderr);
    }
    output_tail(&merged, lines)
}

/// 取输出末尾若干非空行（错误文案用；避免把整段原始输出塞进单行错误）。
fn output_tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if all.is_empty() {
        return "（无输出）".to_string();
    }
    let start = all.len().saturating_sub(lines.max(1));
    all[start..].join(" / ")
}

// ---------------------------------------------------------------------------
// `f -d <drive> --info` 解析（分段多行键值）
// ---------------------------------------------------------------------------

/// `--info` 输出段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// 段头之前/无法识别的段。
    Other,
    /// `[Drive Specific SDF] Embedded Info Strings:`（固件/能力模板）。
    DriveSpecific,
    /// `[Drive Specific SDF] Embedded Status Message:`（状态消息模板）。
    DriveSpecificMessage,
    /// `[Identification SDF] Embedded Info Strings:`（实际状态）。
    Identification,
    /// `[Identification SDF] Drive autodetect string:`。
    IdentificationAutodetect,
}

fn section_from_header(line: &str) -> Section {
    let lower = line.to_ascii_lowercase();
    if lower.contains("drive specific sdf") {
        if lower.contains("embedded info strings") {
            Section::DriveSpecific
        } else if lower.contains("embedded status message") {
            Section::DriveSpecificMessage
        } else {
            Section::Other
        }
    } else if lower.contains("identification sdf") {
        if lower.contains("embedded info strings") {
            Section::Identification
        } else if lower.contains("drive autodetect string") {
            Section::IdentificationAutodetect
        } else {
            Section::Other
        }
    } else {
        Section::Other
    }
}

fn section_str(section: Section) -> Option<&'static str> {
    match section {
        Section::DriveSpecific => Some("driveSpecific"),
        Section::Identification => Some("identification"),
        _ => None,
    }
}

/// 已知 SDF 字段 code（`80xx:<字段名>` 行）。
const CODE_LIBREDRIVE_INFO: u32 = 8000;
const CODE_STATUS: u32 = 8013;
const CODE_PLATFORM: u32 = 8001;
const CODE_FIRMWARE_TYPE: u32 = 8002;
const CODE_FIRMWARE_VERSION: u32 = 8003;
const CODE_DVD_ALL_REGIONS: u32 = 8005;
const CODE_BD_RAW_DATA_READ: u32 = 8006;
const CODE_BD_RAW_METADATA_READ: u32 = 8007;
const CODE_UNRESTRICTED_READ_SPEED: u32 = 8009;
const CODE_FIRMWARE_NAME: u32 = 8015;
const CODE_STATUS_MESSAGE: u32 = 8099;

/// 解析 `f -d <drive> --info` 输出（纯函数；空/未知/非 ASCII 均不 panic、不猜测）。
pub fn parse_sdf_info(output: &str) -> SdfInfo {
    // 输入可能带 UTF-8 BOM（`\u{FEFF}` 不是空白，`trim()` 不会去掉）。
    let output = output.trim_start_matches('\u{FEFF}');
    let mut info = SdfInfo::default();
    let mut section = Section::Other;
    let mut pending: Option<(u32, String)> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            // 字段与值之间可能有空行（真实输出没有，但容忍）。
            continue;
        }
        if line.starts_with('[') {
            section = section_from_header(line);
            pending = None;
            continue;
        }
        if let Some((code, rest)) = split_info_code(line) {
            if (8100..=8199).contains(&code) {
                // 值行（`8105:Enabled` / `8106:Original (unpatched)` / `8100:Yes`）。
                if let Some((field_code, name)) = pending.take() {
                    let value = clean_value(rest);
                    if value.is_empty() {
                        continue;
                    }
                    match section {
                        Section::DriveSpecificMessage if field_code == CODE_STATUS_MESSAGE => {
                            info.status_message_args.push(value);
                        }
                        Section::DriveSpecific | Section::Identification => {
                            if let Some(section_name) = section_str(section) {
                                info.push_field(section_name, field_code, name, value.clone());
                            }
                            apply_drive_field(&mut info, section, field_code, &value);
                        }
                        _ => {}
                    }
                }
                continue;
            }
            // 字段名行（`8013:Status` / `8000:LibreDrive Information`）。
            let name = rest.trim().to_string();
            if section == Section::DriveSpecificMessage && code == CODE_STATUS_MESSAGE {
                info.status_message = Some(name.clone());
                info.status_message_args.clear();
            }
            if code == CODE_LIBREDRIVE_INFO
                && matches!(section, Section::DriveSpecific | Section::Identification)
            {
                info.libredrive_info_present = true;
            }
            pending = Some((code, name));
            continue;
        }
        if let Some(rest) = line.strip_prefix(':') {
            let value = clean_value(rest);
            if value.is_empty() {
                continue;
            }
            if let Some((field_code, name)) = pending.take() {
                match section {
                    Section::DriveSpecificMessage if field_code == CODE_STATUS_MESSAGE => {
                        info.status_message_args.push(value);
                    }
                    Section::DriveSpecific | Section::Identification => {
                        if let Some(section_name) = section_str(section) {
                            info.push_field(section_name, field_code, name, value.clone());
                        }
                        apply_drive_field(&mut info, section, field_code, &value);
                    }
                    Section::IdentificationAutodetect if info.autodetect_string.is_none() => {
                        info.autodetect_string = Some(value);
                    }
                    _ => {}
                }
            } else if section == Section::DriveSpecificMessage && info.status_message.is_some() {
                // 状态消息模板的多个参数行（真机：`:02.1`、`:326A...`）。
                info.status_message_args.push(value);
            } else if section == Section::IdentificationAutodetect
                && info.autodetect_string.is_none()
            {
                info.autodetect_string = Some(value);
            }
            continue;
        }
        // 普通行：SDF.bin 版本/存在性标记；自动识别串。
        if section == Section::IdentificationAutodetect {
            if info.autodetect_string.is_none() {
                info.autodetect_string = Some(line.to_string());
            }
            continue;
        }
        if let Some(version) = parse_sdf_bin_version(line) {
            info.sdf_bin_version = Some(version);
        }
        pending = None;
    }

    info.drive_tool_sdf_present = has_line(output, "Drive Tool SDF present");
    info.drive_specific_sdf_present = has_line(output, "Drive Specific SDF present");
    info.identification_sdf_present = has_line(output, "Identification SDF present");
    info
}

/// 把字段值应用到已知字段（`Drive Specific` 字段优先；实际状态只取 `Identification`）。
fn apply_drive_field(info: &mut SdfInfo, section: Section, code: u32, value: &str) {
    match section {
        Section::Identification => {
            if code == CODE_LIBREDRIVE_INFO {
                info.libredrive_info_present = true;
            }
            if code == CODE_STATUS && info.actual_status.is_none() {
                info.actual_status = Some(value.to_string());
            }
        }
        Section::DriveSpecific => match code {
            CODE_LIBREDRIVE_INFO => info.libredrive_info_present = true,
            CODE_STATUS => {
                if info.template_status.is_none() {
                    info.template_status = Some(value.to_string());
                }
            }
            CODE_PLATFORM => {
                if info.platform.is_none() {
                    info.platform = Some(value.to_string());
                }
            }
            CODE_FIRMWARE_NAME => {
                if info.firmware_name.is_none() {
                    info.firmware_name = Some(value.to_string());
                }
            }
            CODE_FIRMWARE_TYPE => {
                if info.firmware_type.is_none() {
                    info.firmware_type = Some(value.to_string());
                }
            }
            CODE_FIRMWARE_VERSION => {
                if info.firmware_version.is_none() {
                    info.firmware_version = Some(value.to_string());
                }
            }
            CODE_DVD_ALL_REGIONS => {
                if info.dvd_all_regions.is_none() {
                    info.dvd_all_regions = parse_yes_no(value);
                }
            }
            CODE_BD_RAW_DATA_READ => {
                if info.bd_raw_data_read.is_none() {
                    info.bd_raw_data_read = parse_yes_no(value);
                }
            }
            CODE_BD_RAW_METADATA_READ => {
                if info.bd_raw_metadata_read.is_none() {
                    info.bd_raw_metadata_read = parse_yes_no(value);
                }
            }
            CODE_UNRESTRICTED_READ_SPEED => {
                if info.unrestricted_read_speed.is_none() {
                    info.unrestricted_read_speed = parse_yes_no(value);
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// 解析 `80xx:` / `81xx:` 结构化行 → `(code, 冒号后的原文)`（仅 4 位数字、8000..=8199）。
fn split_info_code(line: &str) -> Option<(u32, &str)> {
    let (code, rest) = line.split_once(':')?;
    if code.len() != 4 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let code = code.parse::<u32>().ok()?;
    (8000..=8199).contains(&code).then_some((code, rest))
}

/// 清理值文本（去引号/空白；保留原文其余部分，包括非 ASCII）。
fn clean_value(value: &str) -> String {
    value.trim().trim_matches('"').trim().to_string()
}

/// `SDF.bin version: 0x00A6` → `0x00A6`。
fn parse_sdf_bin_version(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    if !lower.starts_with("sdf.bin version") {
        return None;
    }
    let (_, value) = line.split_once(':')?;
    let value = clean_value(value);
    (!value.is_empty()).then_some(value)
}

/// 严格匹配整行（`Drive Tool SDF present` 等；大小写不敏感，容忍行首尾空白）。
fn has_line(output: &str, needle: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case(needle))
}

/// `Yes`/`No` → `Some(true/false)`；其它文本（未知/本地化）不猜测 → `None`。
pub fn parse_yes_no(value: &str) -> Option<bool> {
    let value = value.trim().trim_matches('"').trim();
    if value.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if value.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 测试（fixture 来自真机 PIONEER F:，不访问光驱/不运行 makemkvcon）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::cli::{RawDrain, RawProcess, RawWait};
    use crate::makemkv::fake_runner::VirtualClock;
    use crate::makemkv::runner::{ProcessState, RawStream, SpawnFailure};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// 真实 `f -d F: --info` 输出（PIONEER BD-RW BDR-211M / FW 1.53；本机实测 stdout 900 字符，
    /// SDF 段已脱敏；`\r` 已由行读取器剥除）。
    const REAL_INFO_FIXTURE: &str = concat!(
        "SDF.bin version: 0x00A6\n",
        "\n",
        "Drive Tool SDF present\n",
        "\n",
        "Drive Specific SDF present\n",
        "\n",
        "[Drive Specific SDF] Embedded Info Strings:\n",
        "8000:LibreDrive Information\n",
        "\n",
        "8013:Status\n",
        "8105:Enabled\n",
        "\n",
        "8001:Drive platform\n",
        ":RS8801\n",
        "\n",
        "8015:Firmware name\n",
        ":PIONEER  BDR-211\n",
        "\n",
        "8002:Firmware type\n",
        "8106:Original (unpatched)\n",
        "\n",
        "8003:Firmware version\n",
        ":1.53/ID60\n",
        "\n",
        "8005:DVD all regions\n",
        "8100:Yes\n",
        "\n",
        "8006:BD raw data read\n",
        "8100:Yes\n",
        "\n",
        "8007:BD raw metadata read\n",
        "8100:Yes\n",
        "\n",
        "8009:Unrestricted read speed\n",
        "8100:Yes\n",
        "\n",
        "\n",
        "[Drive Specific SDF] Embedded Status Message:\n",
        "8099:Using LibreDrive mode (v%1 id=%2)\n",
        ":02.1\n",
        ":326AC8980CA3\n",
        "\n",
        "\n",
        "Identification SDF present\n",
        "\n",
        "[Identification SDF] Embedded Info Strings:\n",
        "8000:LibreDrive Information\n",
        "\n",
        "8013:Status\n",
        "8102:Possible, not yet enabled\n",
        "\n",
        "8001:Drive platform\n",
        ":Pioneer RS8801\n",
        "\n",
        "8003:Firmware version\n",
        ":ID60\n",
        "\n",
        "\n",
        "[Identification SDF] Drive autodetect string:\n",
        "pioneer:SAT :8801:ID60:    :PIONEER :BD-RW   BDR-211M1.53: 20/08/03  :-\n",
    );

    /// 真实 `f -l` 输出（PIONEER F:；`Found N drives(s)` + 序号行 + 缩进 ID 行）。
    const REAL_LIST_FIXTURE: &str = concat!(
        "Found 1 drives(s)\n",
        "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
        "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
    );

    #[test]
    fn parses_real_pioneer_f_info_fixture() {
        let info = parse_sdf_info(REAL_INFO_FIXTURE);
        assert_eq!(info.sdf_bin_version.as_deref(), Some("0x00A6"));
        assert!(info.drive_tool_sdf_present);
        assert!(info.drive_specific_sdf_present);
        assert!(info.identification_sdf_present);
        assert!(info.libredrive_info_present);
        // 实际状态只取 Identification（真机 `Possible, not yet enabled`）。
        assert_eq!(
            info.actual_status.as_deref(),
            Some("Possible, not yet enabled")
        );
        // 模板状态单独保留（真机 `Enabled`），不冒充实际状态。
        assert_eq!(info.template_status.as_deref(), Some("Enabled"));
        assert_eq!(info.platform.as_deref(), Some("RS8801"));
        assert_eq!(info.firmware_name.as_deref(), Some("PIONEER  BDR-211"));
        assert_eq!(info.firmware_type.as_deref(), Some("Original (unpatched)"));
        assert_eq!(info.firmware_version.as_deref(), Some("1.53/ID60"));
        assert_eq!(info.dvd_all_regions, Some(true));
        assert_eq!(info.bd_raw_data_read, Some(true));
        assert_eq!(info.bd_raw_metadata_read, Some(true));
        assert_eq!(info.unrestricted_read_speed, Some(true));
        assert_eq!(
            info.status_message.as_deref(),
            Some("Using LibreDrive mode (v%1 id=%2)")
        );
        assert_eq!(info.status_message_args, vec!["02.1", "326AC8980CA3"]);
        assert_eq!(
            info.autodetect_string.as_deref(),
            Some("pioneer:SAT :8801:ID60:    :PIONEER :BD-RW   BDR-211M1.53: 20/08/03  :-")
        );
        // 全部字段（含 Identification）按出现顺序保留；未知/8000 不丢。
        let codes: Vec<(u32, &str)> = info
            .fields
            .iter()
            .map(|field| (field.code, field.section))
            .collect();
        assert!(codes.contains(&(8001, "driveSpecific")));
        assert!(codes.contains(&(8013, "driveSpecific")));
        assert!(codes.contains(&(8013, "identification")));
        assert!(codes.contains(&(8009, "driveSpecific")));
        assert!(
            info.fields
                .iter()
                .any(|field| field.name == "DVD all regions")
        );
    }

    #[test]
    fn parse_info_tolerates_empty_unknown_and_unicode() {
        // 空输出：全部 None/空，不 panic。
        let empty = parse_sdf_info("");
        assert_eq!(empty, SdfInfo::default());

        // 未知 code/字段/布尔文本：保留原文、布尔不猜测。
        let unknown = parse_sdf_info(concat!(
            "SDF.bin version: 0x00A7\n",
            "[Drive Specific SDF] Embedded Info Strings:\n",
            "8000:LibreDrive Information\n",
            "8013:Status\n",
            "8105:Enabled\n",
            "8098:Vendor extension\n",
            "8104:未来字段值\n",
            "8005:DVD all regions\n",
            "8100:Maybe\n",
        ));
        assert_eq!(unknown.sdf_bin_version.as_deref(), Some("0x00A7"));
        assert!(unknown.libredrive_info_present);
        assert_eq!(unknown.template_status.as_deref(), Some("Enabled"));
        assert_eq!(unknown.dvd_all_regions, None, "未知布尔不猜测");
        let unknown_field = unknown
            .fields
            .iter()
            .find(|field| field.code == 8098)
            .expect("未知 code 保留");
        assert_eq!(unknown_field.name, "Vendor extension");
        assert_eq!(unknown_field.value, "未来字段值", "Unicode 原样保留");

        // UTF-8 BOM + 未知段 + 截断输出不 panic，不把模板状态当实际状态。
        let bom_truncated = parse_sdf_info(
            "\u{FEFF}[Drive Specific SDF] Embedded Info Strings:\n8013:Status\n8105:Enabled\n",
        );
        assert_eq!(
            bom_truncated.actual_status, None,
            "缺 Identification 时不得回退模板"
        );
        assert_eq!(bom_truncated.template_status.as_deref(), Some("Enabled"));
        assert!(!bom_truncated.identification_sdf_present);
    }

    #[test]
    fn parses_real_f_list_fixture() {
        let drives = parse_drive_list(REAL_LIST_FIXTURE);
        assert_eq!(drives.len(), 1);
        let drive = &drives[0];
        assert_eq!(drive.index, 0);
        assert_eq!(drive.device_path, "\\Device\\CdRom0");
        assert_eq!(drive.drive_letter, Some('F'));
        assert_eq!(drive.raw_id, "PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001");
        let identity = drive.identity.as_ref().expect("ID 行解析");
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(identity.product, "BD-RW BDR-211M");
        assert_eq!(identity.firmware, "1.53");
        assert_eq!(identity.serial, "FAKE00000001");
        assert!(requested_drive_matches(&drives, "F:"));
        assert!(!requested_drive_matches(&drives, "G:"));
        assert!(parse_drive_list("").is_empty());
        assert!(parse_drive_list("Found 0 drives(s)\n").is_empty());
    }

    #[test]
    fn drive_info_invocations_are_read_only_f_commands() {
        assert_eq!(
            build_drive_list_invocation("makemkvcon64.exe")
                .unwrap()
                .build(),
            vec!["makemkvcon64.exe", "f", "-l"]
        );
        assert_eq!(
            build_drive_info_invocation("makemkvcon64.exe", "f")
                .unwrap()
                .build(),
            vec!["makemkvcon64.exe", "f", "-d", "F:", "--info"]
        );
        // 原始设备名归一化为盘符；非法值 → `[MAKEMKV_INVALID_ARGUMENT]`。
        assert_eq!(
            build_drive_info_invocation("makemkvcon64.exe", r"\\.\F:")
                .unwrap()
                .args,
            vec!["f", "-d", "F:", "--info"]
        );
        let error = build_drive_info_invocation("makemkvcon64.exe", "a\nb").unwrap_err();
        assert_eq!(error.code(), Some("MAKEMKV_INVALID_ARGUMENT"));
    }

    // ─── 脚本化 fake（同 cli.rs raw 测试策略：虚拟时钟、不 spawn 真实进程）─────

    enum End {
        Exit(i32),
        Hang,
    }

    struct Script {
        lines: Vec<(Duration, RawStream, String)>,
        end: End,
    }

    struct FakeSpawner {
        clock: std::sync::Arc<VirtualClock>,
        scripts: Mutex<VecDeque<Script>>,
        spawned: Mutex<Vec<CliInvocation>>,
        kills: std::sync::Arc<AtomicUsize>,
    }

    impl FakeSpawner {
        fn new(clock: std::sync::Arc<VirtualClock>, scripts: Vec<Script>) -> Self {
            Self {
                clock,
                scripts: Mutex::new(scripts.into()),
                spawned: Mutex::new(Vec::new()),
                kills: std::sync::Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl RawProcessSpawner for FakeSpawner {
        fn spawn(&self, invocation: &CliInvocation) -> Result<Box<dyn RawProcess>, SpawnFailure> {
            self.spawned.lock().unwrap().push(invocation.clone());
            let script = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| SpawnFailure::new("fake spawner 没有剩余脚本"))?;
            Ok(Box::new(FakeProcess {
                script,
                index: 0,
                base: self.clock.elapsed(),
                clock: self.clock.clone(),
                kills: self.kills.clone(),
                killed: false,
                ended: false,
                exit_code: None,
            }))
        }
    }

    struct FakeProcess {
        script: Script,
        index: usize,
        base: Duration,
        clock: std::sync::Arc<VirtualClock>,
        kills: std::sync::Arc<AtomicUsize>,
        killed: bool,
        ended: bool,
        exit_code: Option<i32>,
    }

    impl RawProcess for FakeProcess {
        fn next_chunk(&mut self, timeout: Duration) -> RawWait {
            if self.killed || self.ended {
                return RawWait::Eof;
            }
            if self.index < self.script.lines.len() {
                let (offset, stream, line) = self.script.lines[self.index].clone();
                let target = self.base + offset;
                let now = self.clock.elapsed();
                if target <= now {
                    self.index += 1;
                    return RawWait::Chunk(stream, line);
                }
                if target <= now + timeout {
                    self.clock.advance_to(target);
                    self.index += 1;
                    return RawWait::Chunk(stream, line);
                }
                self.clock.advance_to(now + timeout);
                return RawWait::Timeout;
            }
            match self.script.end {
                End::Exit(code) => {
                    self.ended = true;
                    self.exit_code = Some(code);
                    RawWait::Eof
                }
                End::Hang => {
                    let now = self.clock.elapsed();
                    self.clock.advance_to(now + timeout);
                    RawWait::Timeout
                }
            }
        }

        fn try_chunk(&mut self) -> RawDrain {
            if self.killed || self.ended {
                return RawDrain::Eof;
            }
            if self.index < self.script.lines.len() {
                let (offset, stream, line) = self.script.lines[self.index].clone();
                if self.base + offset <= self.clock.elapsed() {
                    self.index += 1;
                    return RawDrain::Chunk(stream, line);
                }
            }
            RawDrain::Empty
        }

        fn try_wait(&mut self) -> ProcessState {
            if self.ended || self.killed {
                return ProcessState::Exited(self.exit_code);
            }
            ProcessState::Running
        }

        fn kill(&mut self) {
            self.killed = true;
            self.ended = true;
            self.kills.fetch_add(1, Ordering::SeqCst);
        }

        fn exit_code(&mut self) -> Option<i32> {
            self.exit_code
        }
    }

    fn line(text: &str) -> String {
        text.to_string()
    }

    fn script(lines: Vec<&str>, end: End) -> Script {
        Script {
            lines: lines
                .into_iter()
                .map(|text| (Duration::ZERO, RawStream::Stdout, line(text)))
                .collect(),
            end,
        }
    }

    fn limits() -> RawLimits {
        RawLimits::with_timeout(Duration::from_secs(20))
    }

    #[test]
    fn run_drive_details_lists_then_reads_selected_drive() {
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![
                script(
                    vec![concat!(
                        "Found 1 drives(s)\n",
                        "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
                        "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
                    )],
                    End::Exit(0),
                ),
                script(REAL_INFO_FIXTURE.lines().collect::<Vec<_>>(), End::Exit(0)),
            ],
        );
        let cancel = CancelFlag::new();
        let run = run_drive_details(
            "makemkvcon64.exe",
            Some("f"),
            &spawner,
            clock.as_ref(),
            &cancel,
            &limits(),
        )
        .expect("fake 执行成功");
        assert_eq!(run.selected_drive.as_deref(), Some("F:"));
        assert_eq!(run.drives.len(), 1);
        assert_eq!(run.info.as_ref().unwrap().stdout, REAL_INFO_FIXTURE);
        let parsed = run.parsed.as_ref().unwrap();
        assert_eq!(parsed.platform.as_deref(), Some("RS8801"));
        assert_eq!(parsed.firmware_name.as_deref(), Some("PIONEER  BDR-211"));
        let spawned = spawner.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 2, "先 f -l 再 f --info");
        assert_eq!(spawned[0].args, vec!["f", "-l"]);
        assert_eq!(spawned[1].args, vec!["f", "-d", "F:", "--info"]);
    }

    #[test]
    fn run_drive_details_rejects_unknown_drive_without_spawning_info() {
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![script(
                vec![concat!(
                    "Found 1 drives(s)\n",
                    "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
                    "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
                )],
                End::Exit(0),
            )],
        );
        let error = run_drive_details(
            "makemkvcon64.exe",
            Some("G"),
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &limits(),
        )
        .expect_err("G: 不在 f -l 列表");
        assert_eq!(error.code(), Some("MAKEMKV_DRIVE_NOT_FOUND"));
        assert!(error.message.contains("F:"), "列出可用驱动器：{error}");
        assert_eq!(
            spawner.spawned.lock().unwrap().len(),
            1,
            "不得为未知名单再跑 --info"
        );

        // 空列表 → 同样明确报错（不静默返回空字段）。
        let clock = std::sync::Arc::new(VirtualClock::new());
        let empty_spawner = FakeSpawner::new(
            clock.clone(),
            vec![script(vec!["Found 0 drives(s)"], End::Exit(0))],
        );
        let empty = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &empty_spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &limits(),
        )
        .expect_err("无驱动器");
        assert_eq!(empty.code(), Some("MAKEMKV_DRIVE_NOT_FOUND"));
    }

    #[test]
    fn run_drive_details_timeout_kills_and_keeps_captured_output() {
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![Script {
                lines: vec![(
                    Duration::ZERO,
                    RawStream::Stdout,
                    "talking to drive...".to_string(),
                )],
                end: End::Hang,
            }],
        );
        let started = clock.elapsed();
        let error = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &RawLimits::with_timeout(Duration::from_secs(5)),
        )
        .expect_err("f -l 超时");
        assert_eq!(error.code(), Some("MAKEMKV_TIMEOUT"));
        assert_eq!(
            clock.elapsed().saturating_sub(started),
            Duration::from_secs(5),
            "按注入时钟推进到超时"
        );
        assert_eq!(spawner.kills.load(Ordering::SeqCst), 1, "超时必须 kill");
        assert!(error.message.contains("talking to drive"), "{error}");

        // 取消：同样 kill、返回稳定错误码。
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![script(vec!["Found 1 drives(s)"], End::Hang)],
        );
        let cancel = CancelFlag::new();
        cancel.cancel();
        let cancelled = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &spawner,
            clock.as_ref(),
            &cancel,
            &limits(),
        )
        .expect_err("取消");
        assert_eq!(cancelled.code(), Some("MAKEMKV_CANCELLED"));
    }

    #[test]
    fn info_timeout_is_reported_as_run_outcome_not_error() {
        // --info 超时：不 reject（保留 raw 输出/outcome），由 DTO 展示。
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![
                script(
                    vec![concat!(
                        "Found 1 drives(s)\n",
                        "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
                        "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
                    )],
                    End::Exit(0),
                ),
                Script {
                    lines: vec![(
                        Duration::ZERO,
                        RawStream::Stdout,
                        "SDF.bin version: 0x00A6".to_string(),
                    )],
                    end: End::Hang,
                },
            ],
        );
        let run = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &RawLimits::with_timeout(Duration::from_secs(2)),
        )
        .expect("--info 超时仍返回结果");
        let info = run.info.as_ref().unwrap();
        assert_eq!(info.outcome, RawOutcome::TimedOut);
        assert!(info.stdout.contains("SDF.bin version"), "保留已捕获输出");
        assert_eq!(
            run.parsed.as_ref().unwrap().sdf_bin_version.as_deref(),
            Some("0x00A6")
        );
    }

    #[test]
    fn list_failure_cases_report_stable_codes() {
        // 非 0 退出 + 无驱动列表 → EXIT_FAILED。
        let clock = std::sync::Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![Script {
                lines: vec![(
                    Duration::ZERO,
                    RawStream::Stderr,
                    "Error: no drives found".to_string(),
                )],
                end: End::Exit(1),
            }],
        );
        let error = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &limits(),
        )
        .expect_err("f -l 失败");
        assert_eq!(error.code(), Some("MAKEMKV_EXIT_FAILED"));
        assert!(error.message.contains("Error: no drives found"), "{error}");

        // spawn 失败 → SPAWN_FAILED。
        let clock = std::sync::Arc::new(VirtualClock::new());
        let failing = FailingSpawner;
        let error = run_drive_details(
            "makemkvcon64.exe",
            Some("F"),
            &failing,
            clock.as_ref(),
            &CancelFlag::new(),
            &limits(),
        )
        .expect_err("spawn 失败");
        assert_eq!(error.code(), Some("MAKEMKV_SPAWN_FAILED"));
    }

    struct FailingSpawner;

    impl RawProcessSpawner for FailingSpawner {
        fn spawn(&self, _invocation: &CliInvocation) -> Result<Box<dyn RawProcess>, SpawnFailure> {
            Err(SpawnFailure::new("找不到 makemkvcon64.exe"))
        }
    }
}
