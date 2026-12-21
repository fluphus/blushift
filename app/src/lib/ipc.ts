/**
 * Tauri 命令封装（前端唯一 IPC 入口）。
 *
 * - 全部命令均为 `async`（后端在 blocking 线程池执行，不会冻结 WebView2）；
 * - 失败时 Tauri 返回诊断字符串或结构化错误，统一用 {@link toErrorMessage} 展示；
 * - 命令分组和调用约定见 `docs/COMMAND-CONTRACT.md`。
 */

import { labels, tr } from "../i18n/text.ts";
import { invoke } from "@tauri-apps/api/core";
import { parseErrorCode } from "./format";
import type {
  AppInfo,
  ArchiveCoverRefreshDto,
  ArchiveDeleteResultDto,
  ArchiveEntryDto,
  ArchiveListDto,
  ArchiveRecordInput,
  CaptureQuery,
  CaptureRecord,
  CheckedCapture,
  ArchiveRecordResultDto,
  ArchiveUpdatePatch,
  AutoUpdateRequestDto,
  AutoUpdateResponseDto,
  BdRipJobStatusDto,
  BdRipRequestDto,
  BdRipStartedDto,
  BgmEpisodesReportDto,
  BgmSearchDto,
  BgmSidecarDto,
  BgmSubjectReportDto,
  BgmTypeFilter,
  EpisodeNfoEntry,
  CdCalibrationIdentityDto,
  CdCalibrationJobStatusDto,
  CdCalibrationOptionsDto,
  CdCalibrationRecordDto,
  CdCalibrationStartedDto,
  CdCalibrationStatusDto,
  CdDriveDto,
  CdJobStatusDto,
  CdMetadataDto,
  CdMetadataSearchDto,
  CdMetadataSearchEntity,
  CdMetadataSettingsDto,
  CdMetadataSettingsUpdateDto,
  CdLyricsImportDto,
  CdLyricsLookupDto,
  CdLyricsLookupRequestDto,
  CdLyricsSettingsDto,
  CdLyricsSettingsUpdateDto,
  CdProbeDto,
  CdRipRequestDto,
  CdRipStartedDto,
  CdTocDto,
  CdToolStatusDto,
  ChapterAiModel,
  ChapterAiPage,
  ChapterAiProvider,
  ChapterApplyDto,
  ChapterApplyInputDto,
  ChapterCaptureDto,
  ChapterOcrDto,
  ChapterOcrEngine,
  ChapterScanDto,
  ChapterToolStatusDto,
  PaddleOcrInstallDto,
  PaddleOcrStatusDto,
  DepsDeployResultDto,
  DepsInstallResultDto,
  DepsLatestInstallResultDto,
  DepsRollbackResultDto,
  DepsStatusDto,
  DepsUpdateChannel,
  DepsUpdateChannelDto,
  DepsUpdatesDto,
  DiscInfoDto,
  DiscListTitlesRequest,
  DiscNavAction,
  DiscProbeStatusDto,
  DiscTitlesDto,
  DriveHelperStatusDto,
  DriveLeaseDto,
  DriveModeApplyDto,
  DriveModeProbeDto,
  DriveModeSettingsDto,
  DriveModeSettingsUpdateDto,
  DriveSelfTestDto,
  DriveStandardInfoDto,
  DriveScenario,
  DriveSummary,
  HeadlessSettings,
  HeadlessStatusDto,
  HostCapabilitiesDto,
  KeydbStatusDto,
  KeydbUpdateResultDto,
  LocalMediaPlanDto,
  LogLevel,
  LogsClearDto,
  LogsExportDto,
  LogsOpenDirDto,
  LogsTailDto,
  MakemkvBackupJobStatusDto,
  MakemkvBackupRequestDto,
  MakemkvBackupStartedDto,
  MakemkvCliDrivesDto,
  MakemkvCliRawResultDto,
  MakemkvCliSettings,
  MakemkvCliSettingsResultDto,
  MakemkvDriveDetailsDto,
  MakemkvFirmwareRequestDto,
  MediaHandoffDto,
  MkvSplitRequestDto,
  MkvSplitResultDto,
  MpvCustomSettings,
  MpvCustomSettingsResultDto,
  MpvCustomSmokeResultDto,
  PlayerEnv,
  PlayerStatus,
  PlatformScanDto,
  PlatformSupportConfigDto,
  PlatformSupportSettings,
  Ps3DecryptReportDto,
  Ps3ExportReportDto,
  Ps3WorkflowReportDto,
  Ps3WorkflowRequest,
  PsDiscImageDto,
  PsDiscWorkflowReportDto,
  PsDiscWorkflowRequest,
  ScsiDriveDto,
  TitleThumbnailsDto,
  TitleThumbnailsRequest,
  TmdbApplyReportDto,
  TmdbMovieReportDto,
  TmdbSearchDto,
  TmdbSettingsDto,
  TmdbSettingsUpdateDto,
  TmdbTvDetailsDto,
  TmdbTvSearchDto,
  TmdbTvSeasonDto,
  VendorLinkKind,
  VendorLinkOpenResultDto,
  VendorLinksEntry,
  WebUiOpenResultDto,
  WebUiSettingsDto,
  WebUiSettingsUpdateDto,
  WebUiStatusDto,
} from "./types";

/** 播放器事件名（后端 `player::PLAYER_EVENT`）。 */
export const PLAYER_EVENT = "player://event";

/** 依赖安装进度事件名（后端 `commands::DEPS_PROGRESS_EVENT`）。 */
export const DEPS_PROGRESS_EVENT = "deps://progress";

/** CD 抓轨进度事件名（后端 `commands::CD_EVENT`；payload `CdProgressEventDto`）。 */
export const CD_EVENT = "cd://event";

/** BD/DVD 抓取进度事件名（后端 `commands::BDRIP_EVENT`；payload `BdRipEventDto`）。 */
export const BDRIP_EVENT = "bdrip://event";

/** MakeMKV 整盘备份事件名（后端 `commands::MAKEMKV_BACKUP_EVENT`；payload `MakemkvBackupEventDto`）。 */
export const MAKEMKV_BACKUP_EVENT = "makemkvbackup://event";

/** 标题探测进度事件名（后端 `commands::DISCPROBE_EVENT`；payload `DiscProbeEventDto`；R61）。 */
export const DISCPROBE_EVENT = "discprobe://event";

/** 标题缩略图进度事件名（后端 `commands::THUMBNAIL_EVENT`；payload `TitleThumbnailEventDto`；R110）。 */
export const THUMBNAIL_EVENT = "thumb://event";

/** MPLS 无损分割 MKV 进度事件名（后端 `commands::MKV_SPLIT_EVENT`；payload `MkvSplitProgressDto`）。 */
export const MKV_SPLIT_PROGRESS_EVENT = "mkvsplit://progress";

/** 插/弹盘事件名（后端 `disc/watcher.rs::DISC_WATCH_EVENT`；payload `DiscChangeEvent`）。 */
export const DISC_EVENT = "disc://event";

/** PS3 任务进度事件名（后端 `platforms::PLATFORM_PROGRESS_EVENT`）。 */
export const PLATFORM_PROGRESS_EVENT = "platforms://progress";

/** 把 invoke 的 reject 值（通常是字符串，不是 Error）统一转成可展示文本。 */
export function toErrorMessage(error: unknown): string {
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") return error.message;
  if (typeof error === "string") return error;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/* ─── SCSI 错误码（`[CODE] 中文说明`，见契约 §7）──────────────────────── */

const SCSI_ERROR_HINTS: Record<string, string> = labels({
  INVALID_DRIVE: "光驱标识无效，请重新选择光驱（Windows 为 A–Z，Linux 为 /dev/sr0–/dev/sr35）。",
  ACCESS_DENIED:
    "硬件诊断需要管理员权限，当前权限不足属正常现象；手动「识别光盘」会按需申请管理员权限进行只读查询，不受影响。",
  UNSUPPORTED_SCSI_PASSTHROUGH: "该设备不支持 SCSI 直通（虚拟光驱/过滤驱动），无法做底层只读诊断。",
  DEVICE_NOT_READY: "光驱不存在或介质已被移除，请检查设备与托盘。",
  DEVICE_BUSY: "光驱被其它程序占用（可能在抓盘/播放），请关闭占用程序后重试。",
  BAD_STATUS: "设备返回 SCSI CHECK CONDITION；可重试，若持续出现请记录错误码。",
  IO_ERROR: "Win32 I/O 错误；可重试，若持续出现请记录错误码。",
  INVALID_REQUEST: "内部请求无效，请保存日志并反馈。",
  SHORT_TRANSFER: "设备返回数据长度不足；可重试一次。",
  NOT_OPTICAL_DRIVE: "目标设备不是光驱。",
  NOT_PIONEER_DRIVE: "该厂商命令仅支持 Pioneer 光驱。",
  ALLOCATION_FAILED: "内存分配失败（可能内存不足），请保存日志并反馈。",
});

/** 从 SCSI 错误字符串中提取稳定错误码（如 `[ACCESS_DENIED] …` → `ACCESS_DENIED`）。 */
export function parseScsiErrorCode(message: string): string | null {
  return parseErrorCode(message);
}

/** 给 SCSI 错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeScsiError(message: string): string | null {
  const code = parseScsiErrorCode(message);
  if (code === null) return null;
  return SCSI_ERROR_HINTS[code] ?? null;
}

/* ─── 驱动模式错误码（R45；同 `[CODE]` 前缀风格）─────────────────────── */

const DRIVE_MODE_ERROR_HINTS: Record<string, string> = labels({
  HELPER_UNAVAILABLE: "驱动模式助手不可用（用户 SID/平台限制）；播放与识别不受影响。",
  HELPER_EXE_NOT_FOUND:
    "未找到驱动权限助手（blushift-drive-helper.exe），请确认它与主程序在同一目录。",
  UAC_CANCELLED:
    "已取消管理员权限请求：驱动模式需要提权助手；可稍后重试。播放/识别不受影响。",
  HELPER_LAUNCH_FAILED: "提权启动失败（系统策略/安全软件可能拦截）；请查看原始错误文本。",
  HELPER_NOT_RUNNING: "驱动模式助手未运行：点击「启动助手」或直接探测/应用，会请求管理员权限。",
  HELPER_CONNECT_TIMEOUT: "等待助手就绪超时：可能仍在启动，或 UAC 提示尚未处理；稍后重试。",
  HELPER_CONNECT_FAILED: "连接驱动模式助手失败；可尝试重新启动助手。",
  HELPER_IO_ERROR: "驱动助手通信异常，重试会自动重启助手。",
  HELPER_AUTH_FAILED: "驱动助手身份校验失败，请重新启动助手。",
  HELPER_DISCONNECTED: "助手连接已断开（可能已退出）：重试会自动重新启动。",
  HELPER_TIMEOUT: "等待助手响应超时：光驱可能忙（抓盘/播放占用）或设备无响应。",
  HELPER_PROTOCOL: "助手协议错误（版本/响应不一致）：请重启应用；持续出现请反馈日志。",
  HELPER_NV_WRITE_DISABLED: "驱动助手未处于 NV 写入模式，已拒绝写入光驱配置。",
  CONFIRM_REQUIRED:
    "抓取 PureRead（Master/Perfect）会写入光驱非易失配置：请先勾选确认复选框再执行；若不需要写 NV，可在驱动模式设置中把「抓取 PureRead」改为 Off。",
  DRIVE_MODE_SETTINGS_INVALID:
    "驱动模式参数无效：仅支持播放档 quiet / performance、抓取档 performance / quiet、PureRead off / master / perfect（小写）。",
  DRIVE_MODE_SETTINGS_UNAVAILABLE:
    "驱动模式设置文件不可用（无法定位 %LOCALAPPDATA%\\Blushift 或写盘失败）；本次可能按默认策略运行。",
  SCENARIO_INVALID: "场景参数无效，仅支持 playback 或 rip。",
  INVALID_DRIVE: "光驱标识无效，请重新选择光驱（Windows 为 A–Z，Linux 为 /dev/sr0–/dev/sr35）。",
  NOT_PIONEER_DRIVE: "非 Pioneer 光驱没有 F4 设置页/PureRead 协议：属正常结果，不是故障。",
  NOT_OPTICAL_DRIVE: "目标设备不是光驱：请检查盘符。",
  DEVICE_BUSY: "光驱被其它程序占用（如 MakeMKV 正在备份）：请关闭占用程序后重试。",
  DEVICE_NOT_READY: "光驱未就绪（无设备/无介质/设备已移除）：请检查光驱。",
  READBACK_MISMATCH:
    "写入后读回不一致：该机型/固件可能不支持 PureRead（如 BDR-UD04），不会自动重试写入。",
  PURE_READ_UNSUPPORTED:
    "该光驱不支持 PureRead（如 BDR-UD04），已取消写入，未改动任何光驱配置。可继续使用关闭 PureRead 的静音或性能档。",
  ACCESS_DENIED: "打开光驱设备被拒绝：需要管理员权限（提权助手执行）。",
  UNSUPPORTED_SCSI_PASSTHROUGH: "该设备不支持 SCSI 直通（虚拟光驱/过滤驱动）。",
});

/** 给驱动模式错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeDriveModeError(message: string): string | null {
  const code = parseScsiErrorCode(message);
  if (code === null) return null;
  return DRIVE_MODE_ERROR_HINTS[code] ?? null;
}

/* ─── 设备租约错误码（R56：播放/抓取/探测同盘互斥）────────────────────────
 *
 * 后端 `drive_lease.rs` 统一返回 `[DRIVE_BUSY] 光驱 F: 正被「播放」占用（pid …）；请先停止…`
 * 或 `[DRIVE_INVALID] …`。所有设备访问命令（player_start / cd_rip_start / cd_probe_toc /
 * scsi_probe_drive）都可能 reject 这两个码，前端按前缀给出可操作提示。
 */

const DRIVE_LEASE_ERROR_HINTS: Record<string, string> = labels({
  DRIVE_BUSY:
    "光驱正被其他操作占用。请先停止播放或取消当前任务后重试；播放中开始抓取时会询问是否先停止播放。",
  DRIVE_INVALID:
    "盘符无效，请重新选择光驱（仅支持 A–Z）。",
});

/** 给设备租约错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeDriveLeaseError(message: string): string | null {
  const code = parseErrorCode(message);
  if (code === null) return null;
  return DRIVE_LEASE_ERROR_HINTS[code] ?? null;
}

/* ─── 应用信息 / 依赖 ─────────────────────────────────────────────────── */

/** 同步纯内存命令。 */
export function appInfo(): Promise<AppInfo> {
  return invoke<AppInfo>("app_info");
}

/**
 * 主机能力快照（`host_capabilities`；无副作用，不访问设备/网络）。
 *
 * 桌面 GUI 返回 `host = "desktop_gui"`；浏览器 WebUI 返回 `host = "webui"`，
 * 桌面专属命令带可展示的中文 `unavailableReason`，前端据此隐藏/禁用入口。
 */
export function hostCapabilities(): Promise<HostCapabilitiesDto> {
  return invoke<HostCapabilitiesDto>("host_capabilities");
}

/**
 * 结构化环境探测（固定 9 项）。
 *
 * 返回类型故意标为 `unknown`：契约允许后端在过渡期返回旧文本形态
 * `string[]`，由 `lib/probe.ts::normalizeProbe` 归一化后再渲染。
 */
export function probeEnvironmentRaw(): Promise<unknown> {
  return invoke<unknown>("probe_environment");
}

/** 只读解析 mpv.exe 路径；`null` = 未找到（不是错误）。 */
export function resolveMpvPath(): Promise<string | null> {
  return invoke<string | null>("resolve_mpv_path");
}

/** 只读解析 JRE8 JAVA_HOME；`null` = 未找到（不是错误）。 */
export function resolveJreHome(): Promise<string | null> {
  return invoke<string | null>("resolve_jre_home");
}

/* ─── 原生文件/目录选择器（Win32 通用对话框；取消返回 null，不是错误）──────── */

/**
 * 文件类型过滤器（后端 `dialog::DialogFilter`，serde camelCase）。
 *
 * `extensions` 只写扩展名（可带 `*.` / `.` 前缀，如 `"mkv"` / `"*.mp4"`）；
 * 传空数组表示该过滤器匹配所有文件（`*.*`）。非法值（空 name、含分号/路径分隔符）会
 * reject `[DIALOG_INVALID_OPTIONS]`。
 */
export interface DialogFilter {
  /** 显示给用户的类型名，如「视频文件」。 */
  name: string;
  /** 扩展名列表。 */
  extensions: string[];
}

/** `dialog_pick_file` 选项（全部可选）。 */
export interface DialogPickFileOptions {
  /** 对话框标题；省略/null = 系统默认标题。 */
  title?: string | null;
  /** 默认路径（绝对路径）；省略/null = 系统默认目录。 */
  defaultPath?: string | null;
  /** 文件类型过滤器（第一项默认选中）；省略/null/空数组 = 显示所有文件。 */
  filters?: DialogFilter[] | null;
}

export function captureHistoryList(): Promise<CaptureRecord[]> {
  return invoke<CaptureRecord[]>("capture_history_list");
}

export function captureHistoryCheck(query: CaptureQuery): Promise<CheckedCapture | null> {
  return invoke<CheckedCapture | null>("capture_history_check", { query });
}

export async function captureHistoryWriteNfos(jobId: string, entries: EpisodeNfoEntry[]): Promise<string[]> {
  const checked = await captureHistoryCheck({ kind: "job", jobId });
  const changed = () => new Error(tr("抓取记录或文件已变化，请重新打开记录。"));
  if (!checked || checked.record.jobId !== jobId) throw changed();
  const indexes = new Map<string, number>();
  checked.record.files.forEach((file, i) => {
    indexes.set(file.path, indexes.has(file.path) ? -1 : i);
  });
  const batch = entries.map(({ path, ...info }) => {
    const fileIndex = indexes.get(path);
    if (fileIndex == null || fileIndex < 0 || !checked.available[fileIndex]) throw changed();
    return { ...info, fileIndex };
  });
  return invoke<string[]>("capture_history_write_nfos", { jobId, entries: batch });
}

export function captureHistoryForget(jobId: string): Promise<void> {
  return invoke<void>("capture_history_forget", { jobId });
}

/** `dialog_pick_folder` 选项（全部可选）。 */
export interface DialogPickFolderOptions {
  /** 对话框标题；省略/null = 系统默认标题。 */
  title?: string | null;
  /** 默认（预选）目录；省略/null = 系统默认位置。 */
  defaultPath?: string | null;
}

/**
 * 打开系统「选择文件」对话框（Win32 `GetOpenFileNameW`；**非 Tauri dialog 插件**）。
 *
 * - 只弹出系统通用对话框：不执行命令、不访问光驱/网络、不读写媒体文件；
 * - 文件必须已存在（`OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST`）；owner = 当前前台窗口；
 * - **用户取消返回 `null`（不是 reject）**；失败 reject 为
 *   `[DIALOG_INVALID_OPTIONS]` / `[DIALOG_INVALID_FILENAME]` / `[DIALOG_PATH_TOO_LONG]` /
 *   `[DIALOG_FAILED]` 中文说明（可直接用 {@link toErrorMessage} 展示）；
 * - 返回的路径原样交给后续命令（如 `playerPlanLocalMedia` / `depsInstall` 的 `offlineZip`），
 *   后端不对该路径做存在性以外的额外解释。
 *
 * 参数映射：Rust `dialog_pick_file(options: Option<dialog::PickFileOptions>)`
 * ← invoke 键 `options`（内层 `defaultPath` 为 camelCase）。
 */
export function dialogPickFile(
  options: DialogPickFileOptions = {},
): Promise<string | null> {
  return invoke<string | null>("dialog_pick_file", {
    options: {
      title: options.title ?? null,
      defaultPath: options.defaultPath ?? null,
      filters: options.filters ?? null,
    },
  });
}

/**
 * 打开系统「选择目录」对话框（Win32 `SHBrowseForFolderW`；**非 Tauri dialog 插件**）。
 *
 * - 只弹出系统通用对话框：不执行命令、不访问光驱/网络；只允许选择本地文件系统目录；
 * - **用户取消返回 `null`（不是 reject）**；失败 reject 为 `[DIALOG_PATH_TOO_LONG]`
 *   （目录路径超过系统 `MAX_PATH` 上限）或 `[DIALOG_FAILED]` 中文说明；
 * - 常见用途：选择抓取输出目录 / 媒体目录（返回路径直接交给后续命令）。
 *
 * 参数映射：Rust `dialog_pick_folder(options: Option<dialog::PickFolderOptions>)`
 * ← invoke 键 `options`（内层 `defaultPath` 为 camelCase）。
 */
export function dialogPickFolder(
  options: DialogPickFolderOptions = {},
): Promise<string | null> {
  return invoke<string | null>("dialog_pick_folder", {
    options: {
      title: options.title ?? null,
      defaultPath: options.defaultPath ?? null,
    },
  });
}

/* ─── R82：mpv 自定义能力（设置 / 兼容性冒烟）────────────────────────────── */

/**
 * 读取自定义 mpv 设置（纯文件读取；损坏 → 默认值 + warning，不 reject）。
 *
 * 返回 `effective` 为后端当前静态启动计划（不执行 mpv）：`source` 为 `bundled` /
 * `custom` / `unavailable`，并始终给出随包兜底路径/版本。
 */
export function mpvCustomSettingsGet(): Promise<MpvCustomSettingsResultDto> {
  return invoke<MpvCustomSettingsResultDto>("mpv_custom_settings_get");
}

/**
 * 保存自定义 mpv 设置（**整体替换**；空路径/关闭开关 = 恢复随包 mpv）。
 *
 * 校验失败 reject `[MPV_CUSTOM_INVALID]`；根目录不可用/写盘失败
 * `[MPV_CUSTOM_SETTINGS_UNAVAILABLE]`。保存本身不运行 mpv。
 */
export function mpvCustomSettingsSet(
  settings: MpvCustomSettings,
): Promise<MpvCustomSettingsResultDto> {
  return invoke<MpvCustomSettingsResultDto>("mpv_custom_settings_set", { settings });
}

/**
 * 测试自定义 mpv 兼容性冒烟（**不启动播放器/不加载媒体/不访问光驱**）。
 *
 * 省略 `settings` = 测试已保存设置；传表单值 = 保存前预览。唯一执行
 * `<mpv.exe> --no-config --version`（5s 超时）。校验失败 reject `[MPV_CUSTOM_INVALID]`；
 * 冒烟失败**不 reject**（看 `passed` / `report.hardFailures`）。
 */
export function mpvCustomSmokeTest(
  settings: MpvCustomSettings | null = null,
): Promise<MpvCustomSmokeResultDto> {
  return invoke<MpvCustomSmokeResultDto>("mpv_custom_smoke_test", { settings });
}

/**
 * `mpv_custom_import_config` 返回：应用管理配置目录 + 导入文件路径 + 覆盖前备份路径。
 *
 * 与 `MpvCustomSettings` 分文件定义（导入命令是独立能力，不改设置文件）。
 */
export interface MpvConfigImportResultDto {
  /** 应用管理的配置目录绝对路径（`%LOCALAPPDATA%\Blushift\mpv-config`）。 */
  configDir: string;
  /** 导入后的 `mpv.conf` 绝对路径。 */
  importedPath: string;
  /** 覆盖前旧文件的备份路径（首次导入/目标不存在时为 `null`）。 */
  backupPath: string | null;
}

/**
 * 导入用户 `mpv.conf` 到应用管理目录（**只复制文件，不执行/不解析配置/脚本**）。
 *
 * - 源必须绝对路径、存在、普通文件、≤1 MiB、UTF-8 且无 NUL；
 * - 目标 `%LOCALAPPDATA%\Blushift\mpv-config\mpv.conf` 已存在时先备份为 `.bak-<时间>`；
 * - 本命令**不改动设置**：成功后调用方应把 `mpvConfigDir` 填为返回的 `configDir` 并保存设置；
 * - 只复制单个文件，`scripts/`、字体、相对 `include` 等依赖不会一起复制；
 * - 校验失败 reject `[MPV_CONFIG_IMPORT_INVALID]`；落盘/根目录不可用
 *   reject `[MPV_CONFIG_IMPORT_FAILED]`。
 */
export function mpvCustomImportConfig(
  sourcePath: string,
): Promise<MpvConfigImportResultDto> {
  return invoke<MpvConfigImportResultDto>("mpv_custom_import_config", { sourcePath });
}

/* ─── 依赖安装向导（R37：deps_*）───────────────────────────────────────── */

/** 读取 manifest 组件安装状态（只读；不联网）。 */
export function depsStatus(): Promise<DepsStatusDto> {
  return invoke<DepsStatusDto>("deps_status");
}

/**
 * 安装/修复一个固定版本组件（**用户显式点击才调用**）。
 *
 * `offlineZip` 为绝对路径时走离线导入（仍强制大小/SHA256 校验）；`null` = 在线下载。
 * `overrideSha256`（R67）：**仅**配合 `offlineZip` 的受控覆盖——用户在本地文件哈希不符
 * 并二次确认后传入「后端错误里给出的实际 SHA256」；后端会重新计算并二次核对，
 * 绝不用于在线下载（传了但没给 offlineZip 会被后端拒绝）。
 * 进度通过 `deps://progress` 事件推送。失败包含 message、errorKind 和可选 actualSha256。
 */
export function depsInstall(
  componentId: string,
  offlineZip: string | null = null,
  overrideSha256: string | null = null,
): Promise<DepsInstallResultDto> {
  return invoke<DepsInstallResultDto>("deps_install", {
    componentId,
    offlineZip,
    overrideSha256,
  });
}

/**
 * 取消安装请求结果（`deps_cancel_install` 返回；DTO 定义在本文件，避免改动共享 `types.ts`）。
 *
 * `cancelled: true` 只代表**取消请求已被安装任务接受**，不代表安装已停止：
 * 安装任务会在下一个检查点（下载分块/解压条目/rename 前）退出，随后 `depsInstall`
 * 以 `[INSTALL_CANCELLED]` reject，`depsStatus` 刷新为「未安装/已取消」。
 */
export interface DepsCancelInstallResult {
  /** 组件 id。 */
  componentId: string;
  /** 固定为 `true`（请求已被接受）。 */
  cancelled: boolean;
  /** 当前任务此前是否已经请求过取消（重复点击幂等）。 */
  alreadyRequested: boolean;
  /** 中文说明（可直接展示）。 */
  message: string;
}

/**
 * 取消正在进行的依赖安装（**真正可取消**：后端置位协作式取消令牌，安装器在下载分块/
 * 解压条目/`staging → 目标` rename 前检查）。
 *
 * - 当前无任务 → reject `[NO_ACTIVE_INSTALL]`；
 * - 该组件任务已结束 → reject `[INSTALL_NOT_RUNNING]`；
 * - 部署/回滚任务 → reject `[CANCEL_NOT_SUPPORTED]`；
 * - 正在安装其它组件 → reject `[INSTALL_BUSY]`；
 * - 安装/latest 正在跑 → 返回 `DepsCancelInstallResult`（重复取消 `alreadyRequested=true`）。
 *
 * 请求被接受后不要立即把 UI 标记成「已取消」：等待 `depsInstall` reject
 * `[INSTALL_CANCELLED]` 或刷新 `depsStatus` 后再展示最终状态（进度见 `deps://progress`）。
 */
export function depsCancelInstall(componentId: string): Promise<DepsCancelInstallResult> {
  return invoke<DepsCancelInstallResult>("deps_cancel_install", { componentId });
}

/** 部署 LibMMBD（MakeMKV → mpv 目录；不下载/不重分发）。 */
export function depsDeployLibmmbd(): Promise<DepsDeployResultDto> {
  return invoke<DepsDeployResultDto>("deps_deploy_libmmbd");
}

/* ─── KEYDB 一键更新（R74/R106：`deps_keydb_*`；aacs + .MakeMKV 双写）────────── */

/**
 * 读取 KEYDB 当前状态（只读；对命中文件计算 SHA256/行数；**不联网、不写盘**）。
 *
 * R106 起返回 aacs 主目标与 `.MakeMKV` 兜底目标各自的状态/大小/更新时间/备份，
 * 以及 `makemkvSyncEnabled`（`keydbSyncMakeMkv`，默认 true）。
 * 运行环境页 KEYDB 卡片加载/刷新时调用；失败拒绝为 `[KEYDB_*] 中文说明`。
 */
export function depsKeydbStatus(): Promise<KeydbStatusDto> {
  return invoke<KeydbStatusDto>("deps_keydb_status");
}

/**
 * 一键更新 KEYDB（**仅用户显式点击**，UI 必须先二次确认）。
 *
 * - `offlineZip` 为绝对路径时从本地 zip 导入；`null` = 在线下载 fvonline 社区日更库
 *   （URL 由后端固定，前端不能传 URL；跟随 302）；
 * - 语义校验（zip 白名单只取 KEYDB.cfg、合法条目行 ≥1000、大小范围等）通过后才备份
 *   `%APPDATA%\aacs\KEYDB.cfg` 为 `.bak` 并原子覆盖（回读 SHA256 校验）；
 * - R106：若 `keydbSyncMakeMkv` 开启（默认），再原子同步到
 *   `%USERPROFILE%\.MakeMKV\KEYDB.cfg`（独立备份 `KEYDB.cfg.blushift.bak`，回读 SHA256）；
 *   该目标失败只产生 `warnings`（`[KEYDB_MAKEMKV_SYNC_FAILED]`）+ `partial=true`，
 *   aacs 成功仍算更新成功；
 * - 社区数据无固定哈希：结果的 `verified` 恒 `false`，卡片须常驻黄色「未校验社区数据」徽标；
 * - 失败 reject `[KEYDB_*]`（可用 `lib/deps.ts::describeDepsError` 配提示），现有文件不变。
 */
export function depsKeydbUpdate(offlineZip: string | null = null): Promise<KeydbUpdateResultDto> {
  return invoke<KeydbUpdateResultDto>("deps_keydb_update", { offlineZip });
}

/**
 * 从 `%APPDATA%\aacs\KEYDB.cfg.bak` 恢复上一次备份（不存在时 reject `[KEYDB_BACKUP_MISSING]`）。
 *
 * R106：恢复**只回滚 aacs 主目标**（不自动改写 `.MakeMKV` 兜底副本）。
 */
export function depsKeydbRestore(): Promise<KeydbUpdateResultDto> {
  return invoke<KeydbUpdateResultDto>("deps_keydb_restore");
}

/* ─── 非随包依赖官方获取入口（R75：`vendor_links` / `open_vendor_link`）──────── */

/**
 * 查询全部官方获取入口（**只读内存快照，不联网、不写盘、不访问光驱**）。
 *
 * 返回 7 个受管理组件（mpv / JRE8 / BD-J jar / libmmbd / keydb / cyanrip / flac）
 * + 2 个不随包分发的外部工具（makemkv / webview2）。每项含官方页面/下载页/直链/
 * 校验文件链接（可空）与中文说明；URL 全部来自仓库根 `deps-lock.json`。
 */
export function vendorLinks(): Promise<VendorLinksEntry[]> {
  return invoke<VendorLinksEntry[]>("vendor_links");
}

/**
 * 用**系统默认浏览器**打开 `deps-lock.json` 中记录的官方链接（**不下载、不安装**）。
 *
 * 前端只传 `componentId + kind`（不能传任意 URL）；后端会再次做 HTTPS + 域名白名单校验。
 * 未知组件/字段 reject `[VENDOR_LINK_UNKNOWN]`；打开失败 `[VENDOR_LINK_OPEN_FAILED]`
 * （UI 应提示改用界面上的「复制链接」）。MakeMKV 永远由用户手动下载安装。
 */
export function openVendorLink(
  componentId: string,
  kind: VendorLinkKind,
): Promise<VendorLinkOpenResultDto> {
  return invoke<VendorLinkOpenResultDto>("open_vendor_link", { componentId, kind });
}

/* ─── 依赖更新检查 / latest 实验频道 / 回滚（R68）──────────────────────── */

/**
 * 检查上游依赖更新（mpv / jre8 / cyanrip / flac 最新版本 + 官方 digest）。
 *
 * **只读检查、不下载/不安装**；结果缓存 24h（`force=true` 强制刷新）。
 * 离线/限流不 reject：返回 `error` 结构化字段，运行环境页其它功能不受影响。
 * 检查失败会被 UI 展示为可复制的诊断条（`error.kind` 决定文案）。
 */
export function depsCheckUpdates(force = false): Promise<DepsUpdatesDto> {
  return invoke<DepsUpdatesDto>("deps_check_updates", { force });
}

/**
 * 切换更新频道（`stable` 默认 / `latest` 实验频道）。
 *
 * **latest 必须 `confirmed=true`**：调用前 UI 必须展示风险文案并让用户二次确认；
 * 未确认时后端返回 `[CHANNEL_CONFIRM_REQUIRED]`。
 */
export function depsSetUpdateChannel(
  channel: DepsUpdateChannel,
  confirmed: boolean,
): Promise<DepsUpdateChannelDto> {
  return invoke<DepsUpdateChannelDto>("deps_set_update_channel", { channel, confirmed });
}

/**
 * 安装上游 latest 版本（实验频道；必须先显式开启 latest）。
 *
 * - 上游有官方 digest：严格校验后直接安装（`status: "installed"`）；
 * - 上游无官方 digest：第一次调用返回 `status: "needsConfirmation"` + `actualSha256`
 *   （**不落盘安装**）；UI 完整展示实际哈希并经用户勾选确认后，带 `trustSha256` 再次调用；
 * - 兼容性冒烟硬性失败 → reject `[LATEST_SMOKE_FAILED]`（不启用、保留旧版）；
 * - 进度复用 `deps://progress` 事件（含 `smoke` 阶段）。
 */
export function depsInstallLatest(
  componentId: string,
  trustSha256: string | null = null,
): Promise<DepsLatestInstallResultDto> {
  return invoke<DepsLatestInstallResultDto>("deps_install_latest", {
    componentId,
    trustSha256,
  });
}

/**
 * 回滚某组件到实验频道安装前的 stable 版本（原子；不重新下载）。
 * 仅对 latest 安装且存在完好上一版本目录的组件可用。
 */
export function depsRollback(componentId: string): Promise<DepsRollbackResultDto> {
  return invoke<DepsRollbackResultDto>("deps_rollback", { componentId });
}

/* ─── CD 抓轨（R55：cd_*；进度事件 `cd://event`）──────────────────────── */

/** 枚举 CD-ROM 盘符（只读；不打开设备/不读盘数据）。 */
export function cdListDrives(): Promise<CdDriveDto[]> {
  return invoke<CdDriveDto[]>("cd_list_drives");
}

/**
 * 免提权探测 Audio CD 的 TOC / 光驱身份 / 读偏移建议（**只读**；不读音频数据）。
 *
 * 失败 reject 为 `[CODE] 中文说明`（`CD_NO_DISC` / `CD_DATA_DISC` / `CD_NOT_AUDIO` 等；
 * 可用 `lib/cd.ts::describeCdError` 配提示）。
 */
export function cdProbeToc(letter: string): Promise<CdProbeDto> {
  return invoke<CdProbeDto>("cd_probe_toc", { letter });
}

/**
 * 查询多源元数据候选 + 可选封面（离线/服务器错误不 reject，只体现在状态字段）。
 *
 * `toc` 传 `cdProbeToc()` 返回的 `toc`（后端会重建校验）。
 * `timeoutMs`：整次查询截止预算（抓轨前自动查询传 15000；省略 = 单请求超时）。
 * `searchQuery`：文本搜索上下文（CD-TEXT/表单；Discogs/iTunes 文本源使用）。
 */
export function cdLookupMetadata(
  toc: CdTocDto,
  fetchCover: boolean,
  timeoutMs: number | null = null,
  searchQuery: string | null = null,
): Promise<CdMetadataDto> {
  return invoke<CdMetadataDto>("cd_lookup_metadata", {
    toc,
    fetchCover,
    timeoutMs,
    searchQuery,
  });
}

/**
 * 按用户选择的 MusicBrainz release 重新获取曲目列表/专辑字段/封面（R89）。
 *
 * `releaseMbid` 必须是 release MBID（后端严格校验 UUID，不发任意 URL）。
 */
export function cdLookupMetadataRelease(
  toc: CdTocDto,
  releaseMbid: string,
  fetchCover: boolean,
  timeoutMs: number | null = null,
): Promise<CdMetadataDto> {
  return invoke<CdMetadataDto>("cd_lookup_metadata_release", {
    toc,
    releaseMbid,
    fetchCover,
    timeoutMs,
  });
}

/**
 * 实验性平台 URL 元数据（R92）：用户手动粘贴**一个**专辑/曲目 URL → 公开页面/公开 API。
 *
 * - 必须 `confirmRisk=true`（用户启用实验来源后主动点击联网查询）；
 * - 设置中 `experimentalPlatformSources` 未开启 → reject `[CD_PLATFORM_SOURCES_DISABLED]`；
 * - Apple Music→iTunes Lookup；Spotify→公开 oEmbed；网易云仅单曲页（专辑页不支持）；
 * - 失败不 reject：来源状态/warnings 承载；封面受 `fetchCover` 控制。
 */
export function cdLookupMetadataPlatformUrl(
  toc: CdTocDto,
  url: string,
  fetchCover: boolean,
  timeoutMs: number | null = null,
  confirmRisk = false,
): Promise<CdMetadataDto> {
  return invoke<CdMetadataDto>("cd_lookup_metadata_platform_url", {
    toc,
    url,
    fetchCover,
    timeoutMs,
    confirmRisk,
  });
}

/** 读取 CD 元数据源设置（自动查询开关 / iTunes / Discogs token 是否配置；不含 token 明文）。 */
export function cdMetadataSettingsGet(): Promise<CdMetadataSettingsDto> {
  return invoke<CdMetadataSettingsDto>("cd_metadata_settings_get");
}

/**
 * 按用户选择的其他来源候选获取详情（R91：iTunes collectionId/trackId；R90：Discogs release）。
 *
 * `kind`：`release`（默认）或 `track`（iTunes 单曲候选）。实验性平台源请用 R92 专用命令。
 */
export function cdLookupMetadataCandidate(
  toc: CdTocDto,
  source: string,
  candidateId: string,
  kind: "release" | "track",
  fetchCover: boolean,
  timeoutMs: number | null = null,
  searchQuery: string | null = null,
): Promise<CdMetadataDto> {
  return invoke<CdMetadataDto>("cd_lookup_metadata_candidate", {
    toc,
    source,
    candidateId,
    kind,
    fetchCover,
    timeoutMs,
    searchQuery,
  });
}

/**
 * 按名称搜索多源候选（R91：iTunes album/song；R90：Discogs）——不涉及 DiscID/TOC。
 *
 * 失败不 reject：离线/限流/来源关闭只体现在 `sources[].status` / `warnings`。
 */
export function cdSearchMetadata(
  query: string,
  entity: CdMetadataSearchEntity = "album",
  timeoutMs: number | null = null,
): Promise<CdMetadataSearchDto> {
  return invoke<CdMetadataSearchDto>("cd_search_metadata", {
    query,
    entity,
    timeoutMs,
  });
}

/**
 * 保存 CD 元数据源设置（原子写本地设置文件）。
 *
 * 错误：`CD_METADATA_SETTINGS_INVALID` / `CD_METADATA_RISK_CONFIRM_REQUIRED`。
 */
export function cdMetadataSettingsSet(
  settings: CdMetadataSettingsUpdateDto,
): Promise<CdMetadataSettingsDto> {
  return invoke<CdMetadataSettingsDto>("cd_metadata_settings_set", { settings });
}

/* ─── R107：可选歌词（LRCLIB；默认关闭，仅个人使用）────────────────────── */

/** 读取 CD 歌词设置（默认关闭；含法律提示，不回传歌词内容）。 */
export function cdLyricsSettingsGet(): Promise<CdLyricsSettingsDto> {
  return invoke<CdLyricsSettingsDto>("cd_lyrics_settings_get");
}

/**
 * 保存 CD 歌词设置（首次启用必须 `confirmLegal=true`）。
 *
 * 错误：`CD_LYRICS_RISK_CONFIRM_REQUIRED` / `CD_LYRICS_SETTINGS_INVALID`。
 */
export function cdLyricsSettingsSet(
  settings: CdLyricsSettingsUpdateDto,
): Promise<CdLyricsSettingsDto> {
  return invoke<CdLyricsSettingsDto>("cd_lyrics_settings_set", { settings });
}

/**
 * 「获取歌词」：按专辑/曲目 + 时长逐轨查询 LRCLIB（可选；失败/无匹配不阻断抓轨）。
 *
 * 设置关闭时后端不发起任何网络请求，返回 `enabled=false`。
 */
export function cdLyricsLookup(
  request: CdLyricsLookupRequestDto,
): Promise<CdLyricsLookupDto> {
  return invoke<CdLyricsLookupDto>("cd_lyrics_lookup", { request });
}

/** 手动导入本地 `.lrc`/`.txt`（绝对路径；≤ 1 MiB；不联网、不写日志正文）。 */
export function cdLyricsImport(path: string): Promise<CdLyricsImportDto> {
  return invoke<CdLyricsImportDto>("cd_lyrics_import", { path });
}

/** 检查 cyanrip / flac / 官方偏移表就绪状态（只读文件元数据，不运行工具）。 */
export function cdToolStatus(): Promise<CdToolStatusDto> {
  return invoke<CdToolStatusDto>("cd_tool_status");
}

/**
 * KEYDB / DriveOffsets 自动更新（R93/R106）：设置/状态/立即检查/导入官方 bin/回滚。
 *
 * - R106 默认开启（KEYDB/DriveOffsets 均 `auto`、每 7 天；`lib.rs` 启动时后台检查一次）；
 *   显式 `off` 时 `run`/启动检查不联网；
 * - `configure` 可传 `keydbSyncMakeMkv` 切换 KEYDB `.MakeMKV` 兜底同步（默认 true）；
 * - D3：`run` 可传 `components: ["keydb"]` / `["driveOffsets"]` 把「立即检查/更新」限定到
 *   单个组件（省略 = 全部组件；空数组/未知组件 reject `[AUTO_UPDATE_INVALID_COMPONENT]`）；
 * - 网络/写盘在 blocking 线程，失败 reject 为 `[CODE] 中文说明`；
 * - 自动替换可回滚（`.bak`），失败保留旧数据；KEYDB 的 `.MakeMKV` 同步失败只 warning。
 */
export function autoUpdate(request: AutoUpdateRequestDto): Promise<AutoUpdateResponseDto> {
  return invoke<AutoUpdateResponseDto>("auto_update", { request });
}

/**
 * 启动一次 CD 抓轨（立即返回 jobId；进度监听 `cd://event`，结果用 `cdJobStatus()`）。
 *
 * 失败 reject 为 `[CODE] 中文说明`：`CD_TOOL_MISSING` / `CD_RIP_BUSY` / `DRIVE_BUSY`
 * （该光驱正被播放/探测/备份占用，R56 设备租约）/ `CD_INVALID_*`（可用
 * `lib/cd.ts::describeCdError` 配提示；`DRIVE_BUSY` 用 `describeDriveLeaseError`）。
 */
export function cdRipStart(request: CdRipRequestDto): Promise<CdRipStartedDto> {
  return invoke<CdRipStartedDto>("cd_rip_start", { request });
}

/** 取消抓轨（置取消令牌；终态事件 `cancelled`，后端 kill 子进程并清理 staging）。 */
export function cdRipCancel(
  jobId: string | null,
  drive: string | null = null,
): Promise<void> {
  return invoke<void>("cd_rip_cancel", { jobId, drive });
}

/** 读取抓轨任务状态（active 实时进度 + last 终态结果）。 */
export function cdJobStatus(): Promise<CdJobStatusDto> {
  return invoke<CdJobStatusDto>("cd_job_status");
}

/* ─── R94：CD 读偏移校准向导（实验性；进度事件 `cdcal://event`）────────── */

/** 校准进度事件名（后端 `commands::CDCAL_EVENT`；payload `CdCalibrationEventDto`）。 */
export const CDCAL_EVENT = "cdcal://event";

/**
 * 启动读偏移校准（实验性；立即返回 jobId，进度监听 `cdcal://event`）。
 *
 * `method`（R113）：`accurate_rip`（默认，AR 参考盘联网校准）或
 * `eac_reference`（EAC 911 参考盘离线指纹校准；需要表内实体 CD；不联网）。
 *
 * 前置：AR 方法需用户显式确认插入的是**普通商业 CD**且同意联网查询；
 * 缺 cyanrip/flac → `[CD_CAL_TOOL_MISSING]`；同盘被占用 → `[DRIVE_BUSY]`；
 * 已有校准任务 → `[CD_CAL_BUSY]`。**本命令不写设置**，结果需用户确认后 apply。
 */
export function cdCalibrationStart(
  drive: string,
  options?: CdCalibrationOptionsDto,
  referenceDisc?: string | null,
  method?: "accurate_rip" | "eac_reference" | null,
): Promise<CdCalibrationStartedDto> {
  return invoke<CdCalibrationStartedDto>("cd_calibration_start", {
    drive,
    options: options ?? null,
    referenceDisc: referenceDisc ?? null,
    method: method ?? null,
  });
}

/** 取消校准（置取消令牌；读盘阶段后端 kill cyanrip，终态事件 `cancelled`）。 */
export function cdCalibrationCancel(jobId: string): Promise<void> {
  return invoke<void>("cd_calibration_cancel", { jobId });
}

/** 读取校准任务状态（active + last；纯内存）。 */
export function cdCalibrationResult(): Promise<CdCalibrationJobStatusDto> {
  return invoke<CdCalibrationJobStatusDto>("cd_calibration_result");
}

/** 读取指定光驱已保存的校准/手动确认状态（设置文件损坏时返回 warning）。 */
export function cdCalibrationStatus(drive: string): Promise<CdCalibrationStatusDto> {
  return invoke<CdCalibrationStatusDto>("cd_calibration_status", { drive });
}

/**
 * 应用校准/手动确认结果（**必须 confirm=true**；永不自动应用）。
 *
 * - `origin = "accurate_rip_calibration"`：offset 必须来自最近一次 AR 校准结果（后端校验）；
 * - `origin = "eac_reference_disc_calibration"`（R113）：offset 必须来自最近一次 EAC
 *   离线参考盘校准结果；verified 取决于与 DriveOffsets/AR 校准是否一致；
 * - `origin = "manual_confirmation"`：手动确认（未验证徽标）；后端写原子设置文件。
 */
export function cdCalibrationApply(
  drive: string,
  offset: number,
  origin:
    | "accurate_rip_calibration"
    | "eac_reference_disc_calibration"
    | "manual_confirmation",
  confirm: boolean,
  identity?: CdCalibrationIdentityDto | null,
): Promise<CdCalibrationRecordDto> {
  return invoke<CdCalibrationRecordDto>("cd_calibration_apply", {
    drive,
    offset,
    origin,
    confirm,
    identity: identity ?? null,
  });
}

/**
 * 清除校准记录（恢复自动匹配）。
 *
 * `drive` 指定单盘清除；`clearAll=true` 清全部。返回删除条数。
 * R114：清除后同时删除 `.bak` 备份（避免损坏恢复时把已清除记录复活）。
 */
export function cdCalibrationClear(
  drive?: string | null,
  clearAll?: boolean,
): Promise<number> {
  return invoke<number>("cd_calibration_clear", {
    drive: drive ?? null,
    clearAll: clearAll ?? false,
  });
}

/**
 * R114：自动校准（推荐主入口；立即返回 jobId，进度监听 `cdcal://event`）。
 *
 * - 先按优先级解析官方表/已保存已验证校准（**零网络/零音频读取**），命中即完成；
 * - 否则探测 TOC → AR 云端校准（唯一+整轨复核才 verified）→ EAC 911 离线参考盘；
 * - 通过校验的结果立即原子落盘（EAC tentative 单独标记、不自动采用）；
 * - `fixedOffset`：用户显式固定覆盖（优先级 1，不自动改动）；
 * - `force=true`：跳过已保存缓存重新测量（「重新校准」）。
 * - 结果用 {@link cdCalibrationResult} 的 `lastAuto` 读取。
 */
export function cdAutoCalibrate(
  drive: string,
  fixedOffset?: number | null,
  force?: boolean,
): Promise<CdCalibrationStartedDto> {
  return invoke<CdCalibrationStartedDto>("cd_auto_calibrate", {
    drive,
    fixedOffset: fixedOffset ?? null,
    force: force ?? false,
  });
}

/* ─── BD/DVD 抓取（R58：MakeMKV；进度事件 `bdrip://event`）────────────────── */

/**
 * 探测一张 BD/DVD 的标题列表（真实 `makemkvcon info`；**用户显式点击才调用**）。
 *
 * - 物理光驱传 `drive`（如 `"F"`），后端用 `info disc:9999` 的 DRV 行做盘符↔index 映射；
 * - ISO/目录源传 `isoPath` / `filePath`（三选一）；
 * - 返回光盘信息 + 标题表（时长/大小/章节/源 mpls/假轨道诊断）+ `hk`（HK 下载异常）；
 * - **探测进度走 `discprobe://event`**（R61）：UI 可显示「已 N 秒」/HK 横幅，并用
 *   `discProbeCancel` 取消（后端到点主动 kill，不会卡在子进程等待上）；
 * - 失败 reject 为 `[CODE] 中文说明`（`MAKEMKV_MISSING` / `MAKEMKV_NO_DISC` /
 *   `MAKEMKV_TIMEOUT` / `MAKEMKV_HK_STALLED` / `MAKEMKV_HK_UNAVAILABLE` / `DRIVE_BUSY` 等，
 *   可用 `lib/bdrip.ts::describeBdRipError` 配提示）。
 */
export function discListTitles(request: DiscListTitlesRequest = {}): Promise<DiscTitlesDto> {
  return invoke<DiscTitlesDto>("disc_list_titles", { request });
}

/**
 * 取消正在进行的标题探测（R61）：置取消令牌 + 终止 Job Object。
 *
 * R124：多盘并行时 `probeId` 精确取消对应光驱的探测（不影响其它盘）；
 * `probeId` 省略/`null` 仅在**唯一**活动探测时兼容。返回被取消的 probeId。
 * `disc_list_titles` 会以 `[MAKEMKV_CANCELLED]` reject，并在事件通道收到 `phase="cancelled"`。
 */
export function discProbeCancel(probeId?: string | null): Promise<string> {
  return invoke<string>("disc_probe_cancel", { probeId: probeId ?? null });
}

/**
 * R124：读取当前活动标题探测列表（纯内存；不访问设备/不启动进程）。
 *
 * 多盘并行探测时页面重挂/切盘后据此恢复「哪些光驱在探测、各自阶段/已 N 秒」。
 */
export function discProbeStatus(): Promise<DiscProbeStatusDto> {
  return invoke<DiscProbeStatusDto>("disc_probe_status");
}

/**
 * 弹出指定光驱托盘（Windows `IOCTL_STORAGE_EJECT_MEDIA` / Linux `CDROMEJECT`）。
 *
 * - `letter` 是 canonical 光驱标识：Windows `"G"`、Linux `"sr0"`（不是展示徽标 `"G:"`/`"/dev/sr0"`）；
 * - **只由用户显式点击触发**（不得在挂载/刷新/事件里自动调用）；
 * - WebUI 属写操作：浏览器桥自动携带 `X-Blushift-Confirm`，无需前端额外处理；
 * - 失败 reject 为 `[CODE] 中文说明`（`DRIVE_BUSY` / `INVALID_DRIVE` / 平台不支持等）。
 */
export function discEjectTray(letter: string): Promise<string> {
  return invoke<string>("disc_eject_tray", { letter });
}

/**
 * 收回指定光驱托盘（Windows `IOCTL_STORAGE_LOAD_MEDIA` / Linux `CDROMCLOSETRAY`；仅电动托盘支持）。
 *
 * 参数/门禁/失败语义与 {@link discEjectTray} 相同；**只由用户显式点击触发**。
 */
export function discCloseTray(letter: string): Promise<string> {
  return invoke<string>("disc_close_tray", { letter });
}

/**
 * 启动一次 BD/DVD 抓取（立即返回 jobId；进度监听 `bdrip://event`，结果用
 * `makemkvRipStatus()`）。
 *
 * 失败 reject 为 `[CODE] 中文说明`：`MAKEMKV_MISSING` / `MAKEMKV_RIP_BUSY` /
 * `DRIVE_BUSY`（该光驱正被播放/CD 抓取/探测占用）/ `MAKEMKV_INVALID_*` /
 * `MAKEMKV_NO_DISC` 等；运行期失败码含 `MAKEMKV_HK_UNAVAILABLE`（HK 停滞硬失败）/
 * `MAKEMKV_STALLED`（R64：无任何新输出超过 hkFailTimeout，已主动 kill）/
 * `MAKEMKV_PARTIAL`（R65：部分标题已保存完成、其余未完成——看
 * `last.result.status="partial"`，不是「抓取失败」）/ `MAKEMKV_CANCELLED`。
 * R65：终态以 `last.result.status`（success/partial/failed/cancelled）为准；
 * 保存完成消息覆盖全部请求标题时，即使进程随后停滞被 kill 也判 `success` +
 * `[MAKEMKV_TERMINATED_AFTER_SAVE]` 警告；全部可从 `makemkv_rip_status.last`
 * 读取（失败/取消/部分完成也保留 `last.result`）。
 */
export function makemkvRipStart(request: BdRipRequestDto): Promise<BdRipStartedDto> {
  return invoke<BdRipStartedDto>("makemkv_rip_start", { request });
}

/** 取消抓取（置取消令牌 + 终止 Job Object；终态事件 `cancelled`）。 */
export function makemkvRipCancel(
  jobId: string | null,
  drive: string | null = null,
): Promise<void> {
  return invoke<void>("makemkv_rip_cancel", { jobId, drive });
}

/** 读取抓取任务状态（active 实时进度 + last 终态结果；纯内存，无阻塞）。 */
export function makemkvRipStatus(): Promise<BdRipJobStatusDto> {
  return invoke<BdRipJobStatusDto>("makemkv_rip_status");
}

/* ─── 章节名 OCR（单主轨；MPLS 时间 + 菜单 OCR + 写入 MKV）─────────────── */

/**
 * 读取 MPLS 播放列表或 MKV 内嵌章节时间。MKV 不接受 mplsId。
 *
 * - `source`：盘符（`G`/`G:`）、BDMV 目录、`BDMV\PLAYLIST` 目录、`.mpls` 文件或蓝光 ISO
 *   （兼容抓取页的 `iso:`/`file:` 前缀）；
 * - `mplsId`：直接用标题表的 `sourceMpls`（数字 `800` 或 `"00800"`/`"00800.mpls"`）；
 *   省略/`null` = 自动选最长播放列表（单主轨初选）；
 * - 失败 reject 为 `[MPLS_*]` 中文说明（源不存在/ISO 内没有 PLAYLIST/ID 不匹配等）。
 */
export function chapterScan(
  source: string,
  mplsId: number | string | null = null,
): Promise<ChapterScanDto> {
  return invoke<ChapterScanDto>("chapter_scan", { source, mplsId });
}

/**
 * 截取 **PlayerState 当前 mpv 画面**（先 `window` 后 `video` flags）到应用缓存。
 *
 * 播放器未运行 reject `[CHAPTER_PLAYER_NOT_RUNNING]`；截图失败
 * `[CHAPTER_CAPTURE_FAILED]`。只读画面，不控制播放。
 */
export function chapterCaptureMenu(): Promise<ChapterCaptureDto> {
  return invoke<ChapterCaptureDto>("chapter_capture_menu");
}

/**
 * 读取菜单截图并返回 data URL（无需启用 Tauri asset protocol；仅允许读取章节截图缓存）。
 */
export function chapterPreview(imagePath: string): Promise<string> {
  return invoke<string>("chapter_preview", { imagePath });
}

/**
 * 对菜单截图执行 OCR，并按启发式返回 `count` 个章节名候选。
 *
 * - `language`：`en-US`（默认）/ `ja` / `zh-Hans-CN` / `zh-Hant-HK`；仅对 Windows OCR 生效
 *   （Paddle 为多语种自动识别，后端仍校验但不使用该标签）；
 * - `engine`：`auto`（省略 = auto；Paddle 可用则优先，否则 Windows，Paddle 运行期失败
 *   回退 Windows 并写 warning）/ `windows`（只走内置 OCR）/ `paddle`（只走增强；模型缺失
 *   返回 `[OCR_PADDLE_MODELS_MISSING]`，**不会静默换引擎**）；
 * - 只产出**名称**；时间不得取自图片（时间一律用 {@link chapterScan}）；
 * - 失败 reject `[OCR_*]`（语言包缺失/OCR 不可用/超时/模型缺失等）。
 */
export function chapterOcr(
  imagePath: string,
  count: number,
  language: string | null = null,
  engine: ChapterOcrEngine | null = null,
): Promise<ChapterOcrDto> {
  return invoke<ChapterOcrDto>("chapter_ocr", { imagePath, count, language, engine });
}

/** Hosts use separate credential stores. A replacement in WebUI needs the existing browser reference. */
export function chapterAiSaveKey(provider: ChapterAiProvider, keyRef?: string | null): Promise<string> {
  return invoke<string>("chapter_ai_save_key", { provider, ...(keyRef ? { keyRef } : {}) });
}

export function chapterAiForgetKey(provider: ChapterAiProvider, keyRef: string): Promise<void> {
  return invoke<void>("chapter_ai_forget_key", { provider: { ...provider, apiKey: null }, keyRef });
}

export function chapterAiModels(provider: ChapterAiProvider, keyRef: string | null = null): Promise<ChapterAiModel[]> {
  return invoke<ChapterAiModel[]>("chapter_ai_models", { provider, ...(!provider.apiKey && keyRef ? { keyRef } : {}) });
}

export async function chapterAiOcr(
  provider: ChapterAiProvider,
  model: string,
  preview: string,
  count: number,
  keyRef: string | null = null,
  webImagePath?: string,
): Promise<ChapterAiPage> {
  const args = { provider, model, count, ...(!provider.apiKey && keyRef ? { keyRef } : {}) };
  if (webImagePath !== undefined) {
    // Keep large images out of IPC and bind the request to the preview the user saw.
    const bytes = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(preview));
    const previewSha256 = Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, "0")).join("");
    return invoke<ChapterAiPage>("chapter_ai_ocr", { ...args, imagePath: webImagePath, previewSha256 });
  }
  return invoke<ChapterAiPage>("chapter_ai_ocr", { ...args, preview });
}

/**
 * 读取 PaddleOCR 增强引擎状态（**只读本地文件系统，不联网、不自动下载**）。
 *
 * 返回模型是否可用、版本、模型/安装目录、缺失/损坏文件、预计下载大小；UI 打开章节卡时
 * 调用，用于展示「未安装 / 缺文件 / 已就绪」与「下载增强 OCR（约 31 MB）」入口。
 */
export function chapterOcrEngineStatus(): Promise<PaddleOcrStatusDto> {
  return invoke<PaddleOcrStatusDto>("chapter_ocr_engine_status");
}

/**
 * **用户显式触发**下载/校验/原子部署 PP-OCRv6 small det+rec 模型（约 31 MB）。
 *
 * 只有点击「下载增强 OCR」才调用；`engine=auto` 不会触发下载。阻塞线程池执行
 * （15 分钟超时）且可被 {@link chapterOcrCancelInstall} 取消；重复调用
 * reject `[OCR_PADDLE_INSTALL_RUNNING]`。
 */
export function chapterOcrInstallModels(): Promise<PaddleOcrInstallDto> {
  return invoke<PaddleOcrInstallDto>("chapter_ocr_install_models");
}

/**
 * 取消正在进行的 Paddle 模型安装（协作式）。
 *
 * `true` = 已发出取消请求；`false` = 当前没有正在运行的安装。取消后旧模型保持不变，
 * 临时文件由后端清理；安装 promise 以 `[OCR_PADDLE_INSTALL_CANCELLED]` reject。
 */
export function chapterOcrCancelInstall(): Promise<boolean> {
  return invoke<boolean>("chapter_ocr_cancel_install");
}

/**
 * 把「MPLS 章节时间 + 编辑后的章节名」写入 MKV（`mkvpropedit`）。
 *
 * `chapters` 的 `startNs` 必须来自 {@link chapterScan}，名称来自 OCR/用户编辑；
 * 缺 MKVToolNix 报 `[MKVPROPEDIT_NOT_FOUND]`，失败为 `[MKV_*]`/`[CHAPTER_*]`。
 */
export function chapterApply(
  mkvPath: string,
  chapters: ChapterApplyInputDto[],
): Promise<ChapterApplyDto> {
  return invoke<ChapterApplyDto>("chapter_apply", { mkvPath, chapters });
}

/**
 * 只读检测 `mkvpropedit` 是否可用（不执行、不下载、不联网）。
 *
 * 章节名 OCR 卡在用户开始编辑前调用一次：`available=false` 时提前提示安装 MKVToolNix，
 * 避免编辑完 34 章后才在写入阶段失败。失败 reject 为 `[CODE] 中文说明`。
 */
export function chapterToolStatus(): Promise<ChapterToolStatusDto> {
  return invoke<ChapterToolStatusDto>("chapter_tool_status");
}

/** 仅桌面端。null 恢复自动发现，两个命令行工具共用此设置。 */
export function chapterSetToolDirectory(directory: string | null): Promise<ChapterToolStatusDto> {
  return invoke<ChapterToolStatusDto>("chapter_set_tool_directory", { directory });
}

/**
 * 按 **MPLS 真实时间**无损分割/合并 MKV（`mkvmerge --split parts:`）。
 *
 * - `segments[].ranges[].startNs/endNs` 必须来自 {@link chapterScan}；前端不得输入任意时间；
 * - 一段输出可包含多个不连续范围（PlayItem 合并会保留多段拷贝）；
 * - 失败 reject 为 `[CODE] 中文说明`（`MKVMERGE_NOT_FOUND` / `MKV_SPLIT_EXISTS` /
 *   `MKV_SPLIT_NOOP` / `MKV_SPLIT_CANCELLED` / `MKV_SPLIT_UNSUPPORTED_TRACK` /
 *   `MKVMERGE_FAILED` / `MKV_SPLIT_RUNNING`），
 *   可用 `lib/mkvSplit.ts::describeMkvSplitError` 配提示；
 * - 进度监听 {@link MKV_SPLIT_PROGRESS_EVENT}；取消用 {@link chapterMkvSplitCancel}。
 */
export function chapterMkvSplit(request: MkvSplitRequestDto): Promise<MkvSplitResultDto> {
  return invoke<MkvSplitResultDto>("chapter_mkv_split", { request });
}

/**
 * 请求取消正在进行的 MKV 分割（协作式；后端在下一个 mkvmerge 进度检查点终止并清理临时文件）。
 *
 * `true` = 已发出取消请求；`false` = 当前没有正在运行的分割任务。
 */
export function chapterMkvSplitCancel(): Promise<boolean> {
  return invoke<boolean>("chapter_mkv_split_cancel");
}

/**
 * 用系统文件管理器打开输出目录（只允许应用自己产出的目录/路径由后端校验）。
 *
 * 返回可直接展示的中文消息；失败 reject 为 `[CODE] 中文说明`。
 */
export function openOutputDir(path: string): Promise<string> {
  return invoke<string>("open_output_dir", { path });
}

/* ─── MakeMKV 全 CLI 能力（R79/R81；§19）────────────────────────────────── */

/**
 * 运行隐藏 `makemkvcon -r list` 并解析 `DRV` 行（**只枚举光驱；不读盘片数据**）。
 *
 * 与 info/mkv/backup 共用后端固定 exe；f/reg/raw/list 共用单槽位，冲突
 * `[MAKEMKV_CLI_BUSY]`。退出码 0 且无 `DRV` 行 → 空列表（不是错误）。
 * 失败 reject `[MAKEMKV_*]`（可用 `lib/makemkv-cli.ts::describeMakemkvCliError` 配提示）。
 */
export function makemkvCliDrives(): Promise<MakemkvCliDrivesDto> {
  return invoke<MakemkvCliDrivesDto>("makemkv_cli_drives");
}

/**
 * R130：读取 MakeMKV CLI **实际可得**的驱动器详情（**只读**：`f -l` + `f -d <drive> --info`）。
 *
 * - 不需要 `confirmRisk`；与 f/reg/raw/list 共用单槽位（冲突 `[MAKEMKV_CLI_BUSY]`）；
 * - `--info` 超时/取消**不 reject**（`infoOutcome` 判别；原始输出保留）；`f -l` 超时/取消
 *   以及 `f -l` 非 0 且无列表会 reject `[MAKEMKV_*]`；驱动器不在 `f -l` 列表
 *   `[MAKEMKV_DRIVE_NOT_FOUND]`；
 * - 返回的 `unavailable` 是 CLI 未暴露（MakeMKV GUI 内部）的字段，UI 必须如实展示。
 */
export function makemkvDriveDetails(
  drive: string | null = null,
  timeoutMs: number | null = null,
): Promise<MakemkvDriveDetailsDto> {
  return invoke<MakemkvDriveDetailsDto>("makemkv_drive_details", { drive, timeoutMs });
}

/**
 * R132：读取**标准 SCSI/MKB/UDF** 驱动器/盘片详情（只读，不写 NV/固件）。
 *
 * - SCSI 部分需提权 helper（SPTI）：未运行时自动 UAC 启动**只读** helper；
 *   UAC 取消/失败时仍返回 MKB/UDF（应用侧）结果，并通过 `scsiError` + `unknown[]`
 *   逐项说明（不 reject、不静默）。
 * - 只用标准命令：INQUIRY / GET CONFIG(0x0108/0x010C/0x010D) / READ CAPACITY(0x25) /
 *   READ DISC STRUCTURE(0xAD format 0) / READ(10) UDF VDS；MKB/Content000.cer 应用侧只读。
 * - 与 R130 `makemkv_drive_details`（`f -l` + `f --info`，LibreDrive/SDF CLI 组）互补，
 *   UI 应把两组并列展示、来源分别标注。
 */
export function driveStandardInfo(letter: string): Promise<DriveStandardInfoDto> {
  return invoke<DriveStandardInfoDto>("drive_standard_info", { letter });
}

/**
 * R135：执行 SCSI **SEND DIAGNOSTIC(6) default self-test**（只读诊断）。
 *
 * - 序列：INQUIRY → `1D 04 00 00 00 00`（有界 120s）→ 必要时 REQUEST SENSE/轮询；
 *   只读，不写 NV/固件；同步 SPTI 在 helper 内执行，不产生残留子进程；
 * - **不是所有品牌/USB 桥都支持**：`ILLEGAL REQUEST/INVALID FIELD` → 正常结果
 *   `status=SELF_TEST_UNSUPPORTED` + `supported=false`；
 * - 忙/超时 → `supported=null`（未判定，不会误报“不支持”）；
 * - 同盘播放/抓取/探测/CD 任务中 → `error.code=DRIVE_BUSY`（不触碰设备）；
 * - helper 未运行/UAC 取消 → `error.code=UAC_CANCELLED` 等（`status=CANCELLED/ERROR`）；
 * - 自检会占用光驱并可能复位设备：UI 必须在用户显式点击、且提示「勿在抓取/播放时执行」后调用。
 */
export function driveSelfTest(letter: string): Promise<DriveSelfTestDto> {
  return invoke<DriveSelfTestDto>("drive_self_test", { letter });
}

/** 读取 MakeMKV CLI 全局开关默认值（纯文件读取；损坏 → 默认值 + warning，不 reject）。 */
export function makemkvCliSettingsGet(): Promise<MakemkvCliSettingsResultDto> {
  return invoke<MakemkvCliSettingsResultDto>("makemkv_cli_settings_get");
}

/**
 * 保存 MakeMKV CLI 全局开关默认值（**整体替换**；未提供的字段 = 清除该默认值）。
 *
 * 校验失败 reject `[MAKEMKV_INVALID_SETTINGS]`；根目录不可用
 * `[MAKEMKV_SETTINGS_UNAVAILABLE]`。
 */
export function makemkvCliSettingsSet(
  settings: MakemkvCliSettings,
): Promise<MakemkvCliSettingsResultDto> {
  return invoke<MakemkvCliSettingsResultDto>("makemkv_cli_settings_set", { settings });
}

/**
 * 取消当前（或指定 jobId）的 `f`/`reg`/`raw`/`list` 原样命令；返回被取消的 jobId。
 *
 * 无活动命令 `[MAKEMKV_NO_ACTIVE_CLI_RUN]`；id 不匹配 `[MAKEMKV_JOB_NOT_FOUND]`。
 */
export function makemkvCliRunCancel(jobId: string | null = null): Promise<string> {
  return invoke<string>("makemkv_cli_run_cancel", { jobId });
}

/**
 * 执行内置 sdftool `makemkvcon f …`（**危险操作：可能读写/损坏光驱固件**）。
 *
 * 调用前 UI 必须二次确认并传 `confirmRisk=true`，否则后端
 * `[MAKEMKV_RISK_NOT_CONFIRMED]`。超时/取消**不 reject**（`outcome` 判别，
 * 保留 raw stdout/stderr；进程已 kill）。
 */
export function makemkvFirmwareRun(
  request: MakemkvFirmwareRequestDto,
): Promise<MakemkvCliRawResultDto> {
  return invoke<MakemkvCliRawResultDto>("makemkv_firmware_run", { request });
}

/**
 * 执行 `makemkvcon reg <key>`（注册码；**危险操作**：会改变 MakeMKV 注册状态）。
 *
 * `key` 原样作为单个 argv 元素（含空格也不拆分）；`confirmRisk` 必须 true。
 * 超时/取消不 reject（`outcome` 判别）。
 */
export function makemkvReg(
  key: string,
  confirmRisk: boolean,
  timeoutMs: number | null = null,
): Promise<MakemkvCliRawResultDto> {
  return invoke<MakemkvCliRawResultDto>("makemkv_reg", { key, confirmRisk, timeoutMs });
}

/**
 * 专家模式：直接执行 `makemkvcon <args...>`（固定 exe、**无 shell**、参数逐个传递）。
 *
 * **危险操作**：允许任意命令/开关；`confirmRisk` 必须 true。参数限制：非空数组、
 * ≤256 个、每个非空且 ≤8 KiB、无 NUL/换行。超时/取消不 reject（`outcome` 判别）。
 */
export function makemkvRaw(
  args: string[],
  confirmRisk: boolean,
  timeoutMs: number | null = null,
): Promise<MakemkvCliRawResultDto> {
  return invoke<MakemkvCliRawResultDto>("makemkv_raw", { args, confirmRisk, timeoutMs });
}

/**
 * 启动整盘备份（`backup` + 可选 `--decrypt`），**立即返回 jobId**。
 *
 * 进度监听 {@link MAKEMKV_BACKUP_EVENT}，结果/partial 用 {@link makemkvBackupStatus}。
 * 失败 reject `[MAKEMKV_*]`（`MAKEMKV_BACKUP_BUSY` / `MAKEMKV_INVALID_SOURCE` /
 * `MAKEMKV_INVALID_DESTINATION` / `DRIVE_BUSY` 等；可用
 * `lib/makemkv-cli.ts::describeMakemkvCliError` 配提示）。失败/取消**不删除**已写文件。
 */
export function makemkvBackupStart(
  request: MakemkvBackupRequestDto,
): Promise<MakemkvBackupStartedDto> {
  return invoke<MakemkvBackupStartedDto>("makemkv_backup_start", { request });
}

/** 取消备份（置取消令牌 + 终止 Job Object；已写文件保留；终态 ≤1s）。 */
export function makemkvBackupCancel(jobId: string): Promise<void> {
  return invoke<void>("makemkv_backup_cancel", { jobId });
}

/** 读取备份任务状态（active 实时进度 + last 终态结果；纯内存，无阻塞）。 */
export function makemkvBackupStatus(): Promise<MakemkvBackupJobStatusDto> {
  return invoke<MakemkvBackupJobStatusDto>("makemkv_backup_status");
}

/* ─── 光驱 ────────────────────────────────────────────────────────────── */

/** 系统光驱、卷状态和设备型号。空托盘可用，不发 SCSI、不读盘数据。 */
export function discListDrives(): Promise<DriveSummary[]> {
  return invoke<DriveSummary[]>("disc_list_drives");
}

/**
 * 首次列出有盘的光驱、插盘和点选时使用默认的免提权识别。它会读取少量结构数据，
 * 无文件系统时可能读取 TOC。仅显式「识别光盘 / 获取光驱信息」时才允许提权。
 * 后端会经提权 `blushift-drive-helper.exe` 发只读 SPTI（GET CONFIGURATION/READ DISC INFO 等）
 * 判型（`detection:"spti"`），**首次可能弹 UAC**；helper 不可用/UAC 取消/超时会无缝回退文件系统。
 * 自动/隐式路径（插盘 `disc://event` 刷新、启动、自动批量刷新、播放前兜底判型）**必须保持 `false`**，
 * 否则 watcher/后台刷新可能弹 UAC（违反 COMMAND-CONTRACT §1.3/§4.2 设备安全边界）。
 *
 * 参数映射：Rust `allow_spti: Option<bool>` ← invoke 键 `allowSpti`（Tauri 2 camelCase）。
 */
export function discProbeDrive(
  letter: string,
  allowSpti = false,
): Promise<DiscInfoDto> {
  return invoke<DiscInfoDto>("disc_probe_drive", { letter, allowSpti });
}

/**
 * 当前所有光驱的设备租约快照（R78 多驱并发状态；纯内存、不访问设备）。
 *
 * 用于光盘页（CD/BD 抓取）展示「F: 播放中 + G: 探测中」并对同盘操作置灰。
 */
export function discLeaseSnapshot(): Promise<DriveLeaseDto[]> {
  return invoke<DriveLeaseDto[]>("disc_lease_snapshot");
}

/** 只读 SCSI 探测（**仅用户显式触发**；需要管理员权限）。 */
export function scsiProbeDrive(letter: string): Promise<ScsiDriveDto> {
  return invoke<ScsiDriveDto>("scsi_probe_drive", { letter });
}

/* ─── 驱动模式（R45：提权 helper；NV 写入需显式 confirm）───────────────── */

/**
 * 查询提权助手状态（`start=false`/省略 = 只读查询，不启动进程、不弹 UAC）。
 *
 * `start=true` 且助手未运行时会通过 `ShellExecuteExW runas` 启动只读助手（UAC 提示）；
 * 启动失败（含用户取消）不 reject，而是 `running=false` + `lastError`。
 */
export function driveHelperStatus(start = false): Promise<DriveHelperStatusDto> {
  return invoke<DriveHelperStatusDto>("drive_helper_status", { start });
}

/** 只读探测当前驱动模式设置（F4；必要时自动 UAC 启动只读助手）。 */
export function driveModeProbe(letter: string): Promise<DriveModeProbeDto> {
  return invoke<DriveModeProbeDto>("drive_mode_probe", { letter });
}

/**
 * 应用驱动模式场景：`playback` → 播放档（transient）；`rip` → 抓取档 + 按设置的 PureRead。
 *
 * 计划由持久化设置（`drive_mode_settings_get/set`）生成：仅当抓取 PureRead 为
 * `master`/`perfect` 时才是 NV 写入，**必须** `confirm=true`（前端复选框），否则后端在启动
 * 助手前 reject `[CONFIRM_REQUIRED]`；PureRead 被固件静默忽略时返回 `ok=false` + 警告。
 */
export function driveModeApply(
  letter: string,
  scenario: DriveScenario,
  confirm: boolean,
): Promise<DriveModeApplyDto> {
  return invoke<DriveModeApplyDto>("drive_mode_apply", { letter, scenario, confirm });
}

/**
 * 读取驱动模式可配置设置（纯文件读取：不访问光驱、不启动助手、不弹 UAC）。
 *
 * 返回生效设置 + 两场景生效计划 + 来源（default/user）；设置文件损坏/缺失时回退默认策略
 * 并带 `warning`（不 reject）。
 */
export function driveModeSettingsGet(): Promise<DriveModeSettingsDto> {
  return invoke<DriveModeSettingsDto>("drive_mode_settings_get");
}

/**
 * 保存驱动模式设置（原子写；`reset=true` 恢复默认策略）。
 *
 * 枚举取值严格校验（非法值 reject `[DRIVE_MODE_SETTINGS_INVALID]`）；保存后**不会自动应用**
 * ——「下次点击应用」生效（避免保存动作隐式写光驱 NV/弹 UAC）。
 */
export function driveModeSettingsSet(
  update: DriveModeSettingsUpdateDto,
): Promise<DriveModeSettingsDto> {
  return invoke<DriveModeSettingsDto>("drive_mode_settings_set", { update });
}

/* ─── 播放器 ──────────────────────────────────────────────────────────── */

/**
 * 本地媒体错误码提示（`player_plan_local_media`，R48；格式与 SCSI 错误码一致 `[CODE]`）。
 */
const LOCAL_MEDIA_ERROR_HINTS: Record<string, string> = labels({
  LOCAL_MEDIA_INVALID:
    "路径无效，请填写存在的完整路径（支持视频文件、ISO 或原盘文件夹）。",
  LOCAL_MEDIA_UNSUPPORTED:
    "不支持的文件类型：允许 .iso 与常见视频文件（.mkv/.m2ts/.mp4/.avi/.ts/.vob 等），或含 BDMV 的蓝光目录。",
  LOCAL_BDMV_MISSING:
    "目录不是蓝光结构：请选择包含 BDMV 子目录的盘根目录（或直接选择 BDMV 目录）。",
});

/** 给本地媒体错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeLocalMediaError(message: string): string | null {
  const code = parseErrorCode(message);
  if (code === null) return null;
  return LOCAL_MEDIA_ERROR_HINTS[code] ?? null;
}

export interface PlayerStartOptions {
  /** 空串 = 由后端依赖探测解析；也可传 resolveMpvPath() 结果。 */
  mpvExe?: string | null;
  /** bd://menu、bd://mpls/800、本地文件路径，或 ""（仅启动 idle 播放器）。 */
  url: string;
  extraArgs?: string[] | null;
  env?: PlayerEnv | null;
}

/**
 * `player_loadfile` 的 per-file 选项（mpv `loadfile` 第四参数）。
 *
 * 键必须命中后端白名单（`player.rs::ALLOWED_PER_FILE_OPTION_NAMES`）：
 * `bluray-device` / `dvd-device` / `disc-menu` / `start` / `aid` / `sid` / `vid` /
 * `alang` / `slang`；值只允许字符串/数字/布尔（mpv 只接受字符串，后端负责规范化）。
 * 含设备类键（`bluray-device`/`dvd-device`）时后端会先同步该盘设备租约再发 IPC。
 */
export type PlayerPerFileOptions = Record<string, string | number | boolean>;

export function playerStatus(): Promise<PlayerStatus> {
  return invoke<PlayerStatus>("player_status");
}

/**
 * 规划本地媒体播放参数（R48；**只读文件元数据，不启动 mpv、不访问光驱**）。
 *
 * 支持 DVD ISO（`dvd://` + `--dvd-device`）、BDMV 目录（`bd://menu` + `--bluray-device`；
 * R105 起 BDMV 菜单额外带 `--no-osc` + `--fullscreen=yes`：默认全屏、鼠标移动不弹出进度条）
 * 与普通视频文件（路径直接作为 `url`）。返回的 `url`/`extraArgs` 原样交给 {@link playerStart}；
 * `needsJavaHome` 为 true 时先 `resolveJreHome()` 并注入 `env.JAVA_HOME`。
 * 失败 reject 为 `[CODE] 中文说明`（可用 {@link describeLocalMediaError} 配提示）。
 */
export function playerPlanLocalMedia(path: string): Promise<LocalMediaPlanDto> {
  return invoke<LocalMediaPlanDto>("player_plan_local_media", { path });
}

/**
 * 启动 mpv 会话（R56：访问光驱时先申请该盘设备租约）。
 *
 * 失败 reject 为 `[DRIVE_BUSY]`（该光驱正被抓取/探测占用）或其它参数/mpv 路径错误
 * （可用 `describeDriveLeaseError` 给 `[DRIVE_BUSY]` 配提示）。
 */
export function playerStart(options: PlayerStartOptions): Promise<PlayerStatus> {
  return invoke<PlayerStatus>("player_start", {
    mpvExe: options.mpvExe ?? "",
    url: options.url,
    extraArgs: options.extraArgs ?? null,
    env: options.env ?? null,
  });
}

/** 幂等停止（最长约 7s）。 */
export function playerStop(): Promise<void> {
  return invoke<void>("player_stop");
}

/**
 * 向**已在运行**的 mpv 会话切换/加载媒体（`player_loadfile`；不新起进程）。
 *
 * - 仅当 `player_status.running === true` 时可用（无会话后端返回「mpv 未启动」）；
 * - `perFileOpts` 见 {@link PlayerPerFileOptions}：不在白名单的键会被后端**显式拒绝**
 *   （不会静默忽略），所以 UI 只应传白名单内的键；
 * - R63 设备租约：url / per-file 的 `bluray-device`/`dvd-device` 解析到另一台光驱时，
 *   后端会**先申请该盘租约、失败则不发 IPC**（冲突 reject `[DRIVE_BUSY]`）；
 *   切到本地文件/idle 时在 IPC 成功后释放当前会话的播放租约；
 * - 成功只表示 mpv 已接受 `loadfile` 命令；实际加载结果看 `player://event`
 *   （`startFile` / `fileLoaded` / `endFile`）。
 */
export function playerLoadfile(
  url: string,
  perFileOpts: PlayerPerFileOptions | null = null,
): Promise<void> {
  return invoke<void>("player_loadfile", { url, perFileOpts });
}

/**
 * 截图到指定文件（`player_screenshot`；mpv `screenshot-to-file`）。
 *
 * - 仅运行中会话可用（无会话后端返回「mpv 未启动」）；
 * - `path` 必须是**绝对路径且父目录已存在**（后端只校验非空，文件写入由 mpv 完成；
 *   父目录不存在/无权限时失败由 mpv 返回原文，UI 应可复制展示）；
 * - `flags` 缺省 `video`；光盘菜单画面建议 `window`（菜单 overlay 不一定在纯视频帧里），
 *   可组合如 `subtitles+osd`。
 */
export function playerScreenshot(path: string, flags: string | null = null): Promise<void> {
  return invoke<void>("player_screenshot", { path, flags });
}

export function playerDiscnav(
  action: DiscNavAction,
  x: number | null = null,
  y: number | null = null,
): Promise<void> {
  return invoke<void>("player_discnav", { action, x, y });
}

/** 读 mpv 属性原始 JSON（如 pause / disc-menu-active / time-pos）。 */
export function playerGetProperty(name: string): Promise<unknown> {
  return invoke<unknown>("player_get_property", { name });
}

export function playerSetProperty(name: string, value: unknown): Promise<void> {
  return invoke<void>("player_set_property", { name, value });
}

/* ─── R108：Bangumi（bgm.tv）单源刮削 ───────────────────────────────────── */

/**
 * 搜索 Bangumi 条目（用户显式触发；类型过滤 all/anime/movie/music）。
 *
 * - 后端显式 UA + API ≥1.1s 限流 + 域名白名单 + 响应体 ≤1 MiB；
 * - 搜索结果含封面缩略图 `dataUrl`（CSP 限制下不能直接加载远程图）；
 * - 空结果不 reject（`items: []` + warnings）；网络/限流/服务器错误 reject 为
 *   `[BGM_*]` 可复制结构化错误。
 */
export function bgmSearch(
  keyword: string,
  typeFilter: BgmTypeFilter = "all",
): Promise<BgmSearchDto> {
  return invoke<BgmSearchDto>("bgm_search", { keyword, typeFilter });
}

/**
 * 获取 Bangumi 条目的各集标题（**仅用户点选条目时调用**，不自动请求）。
 *
 * - 默认返回正片，specials 只取特别篇（`number` / `title` / `titleCn`），
 *   供拆集后按集号或顺序一键填写分集标题；
 * - 只读，不写盘、不改切点；时间与切点仍只来自 MPLS；
 * - 失败为 `[BGM_*]` 结构化错误，警告保留在 `warnings`。
 */
export function bgmEpisodes(subjectId: number, specials = false): Promise<BgmEpisodesReportDto> {
  return invoke<BgmEpisodesReportDto>("bgm_episodes", { subjectId, specials });
}

/**
 * 获取 Bangumi 条目详情（infobox/标签/封面预览；音乐类型含曲目表）。
 *
 * 曲目表缺失/获取失败只体现在 `warnings`（不 reject）；确定性错误为 `[BGM_*]`。
 */
export function bgmSubject(id: number): Promise<BgmSubjectReportDto> {
  return invoke<BgmSubjectReportDto>("bgm_subject", { id });
}

/**
 * 应用 Bangumi 条目（**仅用户点击应用时**调用）。
 *
 * - `outputPath`：BD/DVD 传输出媒体绝对路径（或已存在目录）；CD 传 `""`；
 * - `writeCover`：是否下载封面（≤10 MiB；失败不影响 NFO/JSON）；
 * - `mediaKind`：`video` / `music`（缺省按条目类型；音乐 → 只缓存封面）；
 * - 写盘文件：`<stem>.nfo` + `<stem>.bangumi.json` + `<stem>-poster.jpg`（BD/DVD），
 *   **不重新封装/不修改媒体文件**；覆盖已存在文件会在 `overwritten` 列出。
 */
export function bgmWriteSidecar(
  outputPath: string,
  subjectId: number,
  writeCover: boolean,
  mediaKind: "video" | "music" | null = null,
): Promise<BgmSidecarDto> {
  return invoke<BgmSidecarDto>("bgm_write_sidecar", {
    outputPath,
    subjectId,
    writeCover,
    mediaKind,
  });
}

/* ─── R136：TMDB 影视元数据刮削（BD/DVD；凭据只在本机）────────────────── */

/**
 * 读取 TMDB 本机设置（**不回传密钥明文**，只返回 `apiKeyConfigured`）。
 *
 * - 密钥由后端用 Windows DPAPI 加密保存在 `%LOCALAPPDATA%\Blushift\tmdb-settings.json`；
 * - 读取失败/解密失败在 `warning` 里说明（不阻塞页面）。
 */
export function tmdbSettingsGet(): Promise<TmdbSettingsDto> {
  return invoke<TmdbSettingsDto>("tmdb_settings_get");
}

/**
 * 保存 TMDB 本机设置（密钥用 DPAPI 加密落盘；可显式清除）。
 *
 * - `apiKey`：非空 = 保存新密钥；空/省略 = 保持原值；
 * - `clearApiKey: true` = 清除已保存密钥；
 * - `language`：`zh-CN`（默认）/`zh-TW`/`ja`/`en-US` 等。
 */
export function tmdbSettingsSet(
  update: TmdbSettingsUpdateDto,
): Promise<TmdbSettingsDto> {
  return invoke<TmdbSettingsDto>("tmdb_settings_set", { update });
}

/**
 * 搜索 TMDB 电影（**仅用户点击搜索时联网**；不会自动搜索/后台轮询）。
 *
 * - `keyword`：作品名（中文/原名均可）；`year`：可选年份过滤；
 * - `language`：语言（`null` = 使用本机设置，默认 `zh-CN`）；
 * - `apiKey`：可选；传入则**本次**使用（不落盘），为空则使用本机已保存密钥；
 * - 结果含海报缩略图 `dataUrl`（CSP 限制下不能直接加载远程图）；
 * - 空结果不 reject（`items: []` + warnings）；错误为 `[TMDB_*]` 可复制结构化错误。
 */
export function tmdbSearch(
  keyword: string,
  year: number | null = null,
  language: string | null = null,
  apiKey: string | null = null,
): Promise<TmdbSearchDto> {
  return invoke<TmdbSearchDto>("tmdb_search", { keyword, year, language, apiKey });
}

/**
 * 获取 TMDB 电影详情（类型/片长/导演/编剧/演员 + 海报预览）。
 *
 * 确定性错误为 `[TMDB_*]`（如 `TMDB_NOT_IN_DATABASE` / `TMDB_AUTH_FAILED`）。
 */
export function tmdbMovie(
  id: number,
  language: string | null = null,
  apiKey: string | null = null,
): Promise<TmdbMovieReportDto> {
  return invoke<TmdbMovieReportDto>("tmdb_movie", { id, language, apiKey });
}

/**
 * 搜索 TMDB 电视剧（**仅用户点击搜索时联网**；不会自动搜索/后台轮询）。
 *
 * - `keyword`：剧名（中文/原名均可）；`year`：可选首播年份过滤；
 * - `language`：`zh-CN` / `ja` / `en-US`（`null` = 使用本机设置）；
 * - 空结果不 reject（`items: []`）；未配置密钥为 `[TMDB_API_KEY_MISSING]`。
 */
export function tmdbTvSearch(
  keyword: string,
  year: number | null = null,
  language: string | null = null,
): Promise<TmdbTvSearchDto> {
  return invoke<TmdbTvSearchDto>("tmdb_tv_search", {
    keyword,
    year: year ?? null,
    language: language ?? null,
  });
}

/**
 * 获取 TMDB 电视剧详情（季列表 + 来源链接；用于自动选择第 1 季）。
 *
 * 确定性错误为 `[TMDB_*]`（如 `TMDB_NOT_IN_DATABASE` / `TMDB_AUTH_FAILED`）。
 */
export function tmdbTvDetails(
  tvId: number,
  language: string | null = null,
): Promise<TmdbTvDetailsDto> {
  return invoke<TmdbTvDetailsDto>("tmdb_tv_details", {
    tvId,
    language: language ?? null,
  });
}

/**
 * 获取 TMDB 电视剧某一季的各集标题（**仅用户点选剧集/季度时调用**）。
 *
 * `seasonNumber` 从 1 开始（0 = 特别篇）；返回按集号排序的单集名，
 * 供拆集后按集号/顺序一键填写分集标题。
 */
export function tmdbTvSeason(
  tvId: number,
  seasonNumber: number,
  language: string | null = null,
): Promise<TmdbTvSeasonDto> {
  return invoke<TmdbTvSeasonDto>("tmdb_tv_season", {
    tvId,
    seasonNumber,
    language: language ?? null,
  });
}

export function episodeWriteNfos(entries: EpisodeNfoEntry[]): Promise<string[]> {
  return invoke<string[]>("episode_write_nfos", { entries });
}

/**
 * 应用 TMDB 电影：写 Kodi movie NFO + 海报到指定输出目录/文件旁。
 *
 * - 文件目标（`D:\Rips\Movie.mkv`）：`Movie.nfo` + `Movie-poster.jpg` 同目录；
 * - 目录目标：`movie.nfo` + `poster.jpg`；
 * - `writePoster`：是否下载海报（≤10 MiB；失败不影响 NFO，但绝不写半截图片）；
 * - 覆盖同名文件会在 `overwritten` 列出；**不重新封装/不修改媒体文件**。
 */
export function tmdbApply(
  outputPath: string,
  movieId: number,
  writePoster: boolean,
  language: string | null = null,
  apiKey: string | null = null,
): Promise<TmdbApplyReportDto> {
  return invoke<TmdbApplyReportDto>("tmdb_apply", {
    outputPath,
    movieId,
    writePoster,
    language,
    apiKey,
  });
}

/* ─── R110：光盘页逐轨画面缩略图 ─────────────────────────────────────── */

/**
 * 抽帧一批标题的缩略图（**一个 mpv 会话**；批量越大越省 AACS/进程启动开销）。
 *
 * - 每项给标题 id + 来源 playlist + 时长；`positionsSeconds` 为空 = 后端默认 25%；
 * - 物理盘在整批抽帧期间持有设备租约（同盘播放/抓取 → reject `[DRIVE_BUSY]`）；
 * - 进度通过 {@link THUMBNAIL_EVENT}（每完成一帧一条，payload 含 dataURL）；
 * - 单帧失败在返回的 `frames[].error`（`[THUMBNAIL_*]`，可复制），不影响其它帧；
 * - 失败 reject 为 `[CODE] 中文说明`（`THUMBNAIL_*` / `DRIVE_BUSY` 等）。
 */
export function discTitleThumbnails(
  request: TitleThumbnailsRequest,
): Promise<TitleThumbnailsDto> {
  return invoke<TitleThumbnailsDto>("disc_title_thumbnails", { request });
}

/** 取消当前缩略图批次（幂等；批次的 mpv 会话统一 quit、租约随之释放）。 */
export function discTitleThumbnailCancel(): Promise<void> {
  return invoke<void>("disc_title_thumbnail_cancel");
}


/* ─── R116：全局运行日志（logs_*）────────────────────────────────────── */

/** `logs_*` 错误码 → 可操作提示（`error-note` 的 hint 展示）。 */
const LOG_ERROR_HINTS: Record<string, string> = labels({
  LOG_EXPORT_INVALID_PATH:
    "导出路径无效：需为完整路径、父目录已存在，且扩展名仅限 .jsonl / .ndjson / .txt / .log。",
  LOG_EXPORT_PROTECTED_PATH:
    "导出路径受保护：不能写入系统目录、应用安装目录、Blushift 数据目录或日志目录本身。",
  LOG_EXPORT_IO: "写入导出文件失败：请检查目标目录权限/磁盘空间/文件是否被占用。",
  LOG_CLEAR_IO: "内存日志已清空，但部分持久化文件删除失败：可稍后重试或手动删除日志目录。",
  LOG_DIR_UNAVAILABLE:
    "日志目录不可用（仅内存日志）：请检查 %LOCALAPPDATA% 或便携数据目录的写入权限。",
  LOG_OPEN_DIR_FAILED: "打开日志目录失败：请确认系统资源管理器可用。",
  LOG_INVALID_LEVEL: "日志等级无效，仅支持 error / warn / info / debug。",
  LOG_INTERNAL_ERROR: "日志模块内部错误：可重试；持续失败请反馈日志弹窗中的错误文本。",
});

/** 给 `logs_*` 错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeLogError(message: string): string | null {
  const code = parseErrorCode(message);
  if (code === null) return null;
  return LOG_ERROR_HINTS[code] ?? null;
}

/** `logs_tail` 查询参数（全部可选；level 为「最低等级」语义）。 */
export interface LogsTailOptions {
  /** 单次条数（缺省 200；上限 500）。 */
  limit?: number | null;
  /** 最低等级过滤（error 只显示错误；warn 显示错误+警告；null/省略 = 全部）。 */
  level?: LogLevel | null;
  /** 关键词（大小写不敏感；匹配 message/target/context）。 */
  query?: string | null;
}

/**
 * 读取全局运行日志尾部（最新在前；纯内存快照，不访问光驱/不联网）。
 *
 * 返回 `persistent=false`/`warning` 时表示持久化不可用（仅内存日志），UI 应提示用户。
 */
export function logsTail(options: LogsTailOptions = {}): Promise<LogsTailDto> {
  return invoke<LogsTailDto>("logs_tail", {
    limit: options.limit ?? null,
    level: options.level ?? null,
    query: options.query ?? null,
  });
}

/**
 * 导出当前内存日志到用户指定的绝对路径（JSONL 或文本，由扩展名决定）。
 *
 * 路径在前后端双重校验（绝对路径/扩展名白名单/拒绝系统与应用目录）；失败 reject 为
 * `[LOG_*]`（可用 {@link describeLogError} 配提示）。
 */
export function logsExport(path: string): Promise<LogsExportDto> {
  return invoke<LogsExportDto>("logs_export", { path });
}

/** 清空内存日志 + 删除应用管理的持久化日志文件（前端负责二次确认）。 */
export function logsClear(): Promise<LogsClearDto> {
  return invoke<LogsClearDto>("logs_clear");
}

/** 用系统资源管理器打开日志目录（仅内存模式 reject `[LOG_DIR_UNAVAILABLE]`）。 */
export function logsOpenDir(): Promise<LogsOpenDirDto> {
  return invoke<LogsOpenDirDto>("logs_open_dir");
}

/* ─── A0：档案盒（抓取历史）────────────────────────────────────────────── */

/**
 * 档案变更的**前端进程内**事件名（不经过后端事件总线）。
 *
 * DiscRipPanel / CdPanel 在 `archive_record` 成功后派发；ArchivePanel 监听后刷新列表。
 * 页面是 keep-alive，切页不会卸载，因此不能只依赖 mount 时拉取。
 */
export const ARCHIVE_CHANGED_EVENT = "blushift:archive-changed";

/** 通知已挂载的档案盒页面刷新（无监听者时为空操作）。 */
export function notifyArchiveChanged(): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(new CustomEvent(ARCHIVE_CHANGED_EVENT));
}

/**
 * 读取档案盒列表（索引摘要 + 封面 data URL）。
 *
 * 后端在索引损坏/缺失时从 `entries/*.json` 重建，`warnings` 返回非致命提示；
 * 不访问光驱/网络。列表按最近抓取时间倒序。
 */
export function archiveList(): Promise<ArchiveListDto> {
  return invoke<ArchiveListDto>("archive_list");
}

/** 读取单条完整档案（含 `captures[]` 历史/标题表/曲目/产物哈希清单）。 */
export function archiveGet(id: string): Promise<ArchiveEntryDto> {
  return invoke<ArchiveEntryDto>("archive_get", { id });
}

/**
 * 抓取终态落库（由 DiscRipPanel / CdPanel 自动调用）。
 *
 * 同一 `jobId` 幂等；同一强键（`matchKey`/`discId`）归并到既有卡并追加 capture；
 * 写档案失败只 reject 给调用方 toast 警告，**不影响抓取结果**。
 */
export function archiveRecord(record: ArchiveRecordInput): Promise<ArchiveRecordResultDto> {
  return invoke<ArchiveRecordResultDto>("archive_record", { record });
}

/** 编辑标题/侧脊/备注/标签（字段省略/null = 保持原值）。 */
export function archiveUpdate(
  id: string,
  patch: ArchiveUpdatePatch,
): Promise<ArchiveEntryDto> {
  return invoke<ArchiveEntryDto>("archive_update", { id, patch });
}

/**
 * 导入/替换/移除封面：`sourcePath` 为用户选择的绝对路径，`null` = 移除。
 *
 * 后端只复制到 archive 的 `covers/`（≤8 MiB；按内容校验 JPEG/PNG/WebP），
 * 不引用输出目录、不加载远程图片。
 */
export function archiveSetCover(
  id: string,
  sourcePath: string | null,
): Promise<ArchiveEntryDto> {
  return invoke<ArchiveEntryDto>("archive_set_cover", { id, sourcePath });
}

/**
 * 从档案最近抓取的产物目录重新发现海报并导入封面。
 *
 * - 后端只读扫描产物目录顶层（`poster.jpg` / `poster.png` / `folder.jpg` / `cover.jpg` /
 *   `<stem>-poster.jpg` 等），≤8 MiB、按内容校验 JPEG/PNG/WebP，不跟随符号链接；
 * - 默认 `force=false`：已有**用户手动导入**的封面不会被覆盖，此时返回 `updated=false` +
 *   `error=[ARCHIVE_COVER_PROTECTED]`；用户明确确认后传 `force=true`；
 * - 未找到海报时命令仍成功，返回 `updated=false` + `error=[ARCHIVE_COVER_NOT_FOUND]`；
 * - 发现并导入成功时海报复制到档案库 `covers/`，**不引用/不修改产物目录**。
 */
export function archiveRefreshCover(
  id: string,
  options: { force?: boolean } = {},
): Promise<ArchiveCoverRefreshDto> {
  return invoke<ArchiveCoverRefreshDto>("archive_refresh_cover", {
    id,
    force: options.force ?? false,
  });
}

/**
 * 删除档案记录（默认 `deleteFiles=false`：**只删记录，不删抓取产物**）。
 *
 * A0 后端拒绝对 `deleteFiles=true`；产物路径仅在 UI 展示，不做任何删除。
 */
export function archiveDelete(
  id: string,
  options: { deleteFiles?: boolean } = {},
): Promise<ArchiveDeleteResultDto> {
  return invoke<ArchiveDeleteResultDto>("archive_delete", {
    id,
    deleteFiles: options.deleteFiles ?? false,
  });
}

/**
 * **仅 debug 构建 / `npm run dev`**：写入一条演示档案（无盘也能验证「05 档案盒」页面）。
 *
 * release 构建不注册该命令；调用方必须用 `import.meta.env.DEV` 守卫。
 */
export function archiveSeedDemo(): Promise<ArchiveRecordResultDto> {
  return invoke<ArchiveRecordResultDto>("archive_seed_demo");
}

/* ─── W0：WebUI（只读 HTTP 面板；local / lan / public）────────────────── */

/**
 * 读取 WebUI 设置 + 运行状态。
 *
 * - 含访问 token 明文（仅供本机设置卡复制；`webui_status` 不回传 token）；
 * - `warning` 非空表示设置文件损坏/字段非法已回退（token 可能已重新生成）；
 * - 不启动服务、不访问网络/光驱。
 */
export function webuiSettingsGet(): Promise<WebUiSettingsDto> {
  return invoke<WebUiSettingsDto>("webui_settings_get");
}

/**
 * 保存 WebUI 设置（`enabled` / `bindMode` / `port`；token 保持不变）。
 *
 * 若服务正在运行且绑定模式/端口变化，后端会按新设置自动重启；重启失败时设置仍已保存，
 * 错误体现在返回的 `lastError`/`warning`。
 */
export function webuiSettingsSet(
  update: WebUiSettingsUpdateDto,
): Promise<WebUiSettingsDto> {
  return invoke<WebUiSettingsDto>("webui_settings_set", { update });
}

/**
 * 启动只读面板（幂等）。
 *
 * `local` 只监听 127.0.0.1；`lan`/`public` 监听 0.0.0.0（仍要求 token）。
 * 端口冲突 reject `[WEBUI_BIND_FAILED]`；随后可用 {@link webuiStatus} 读取状态。
 */
export function webuiStart(): Promise<WebUiStatusDto> {
  return invoke<WebUiStatusDto>("webui_start");
}

/** 停止只读面板（幂等；不影响其它功能）。 */
export function webuiStop(): Promise<WebUiStatusDto> {
  return invoke<WebUiStatusDto>("webui_stop");
}

/** 读取只读面板状态（不含 token 明文；含实际绑定模式/URL/暴露警告）。 */
export function webuiStatus(): Promise<WebUiStatusDto> {
  return invoke<WebUiStatusDto>("webui_status");
}

/**
 * 用系统默认浏览器打开运行中的只读面板（**后端只接受自身运行地址**，不接受任意 URL）。
 *
 * 未启动 reject `[WEBUI_NOT_RUNNING]`；系统 opener 失败 reject `[WEBUI_OPEN_FAILED]`。
 */
export function webuiOpenPanel(): Promise<WebUiOpenResultDto> {
  return invoke<WebUiOpenResultDto>("webui_open_panel");
}

/**
 * 外部播放器交接（`webui_media_handoff`）：为允许媒体根内的一个文件铸 15 分钟票据。
 *
 * 返回无损 HTTP Range 直链、`.m3u`（含同目录字幕）与可选 SMB 路径；不转码、不启动播放器。
 * 根外路径/不支持扩展名 reject `[MEDIA_ACCESS_*]`。
 */
export function webuiMediaHandoff(path: string): Promise<MediaHandoffDto> {
  return invoke<MediaHandoffDto>("webui_media_handoff", { path });
}

/* ─── Headless V2：自动抓取（插盘 → 延迟 → 备份/MKV/CD → 弹仓）──────────── */

/**
 * 读取 Headless 设置 + 当前状态（不访问光驱、不启动任何任务）。
 *
 * 返回值包含设置（`settings`）、持久化路径（`settingsPath`）、读取/修复警告
 * （`warning`）与多光驱运行状态（活动 / 排队 / 倒计时 / 待选片 / 最近结果 / 最近事件）。
 */
export function headlessSettingsGet(): Promise<HeadlessStatusDto> {
  return invoke<HeadlessStatusDto>("headless_settings_get");
}

/**
 * 保存 Headless 设置（整体替换）。
 *
 * - 后端校验 `mode` / `mkvScope` / `cdAudioMode` / 输出目录 / Webhook / CD 输出格式，
 *   非法时 reject `[HEADLESS_INVALID]`；
 * - 数值越界由后端按字段钳制；并发上限 1–4；
 * - 更改全局设置会取消倒计时。单独修改某台光驱的设置只取消受影响的待处理任务。
 */
export async function headlessSettingsSet(
  settings: HeadlessSettings,
  expectedRevision?: string,
): Promise<HeadlessStatusDto> {
  try {
    return await invoke<HeadlessStatusDto>("headless_settings_set", { settings, expectedRevision });
  } catch (error) {
    if (parseErrorCode(toErrorMessage(error)) === "HEADLESS_SETTINGS_CONFLICT") {
      throw new Error(tr("部分设置已在别处更改。请重新载入设置，再修改并保存。"));
    }
    throw error;
  }
}

/** 读取 Headless 当前状态（纯内存 + 设置文件读取；可在等待/运行期间轮询）。 */
export function headlessStatus(): Promise<HeadlessStatusDto> {
  return invoke<HeadlessStatusDto>("headless_status");
}

/** 只处理指定光盘的选片请求。null 忽略本次，空数组不是忽略。 */
export function headlessResolveReview(
  reviewId: string,
  titleIds: number[] | null,
): Promise<HeadlessStatusDto> {
  return invoke<HeadlessStatusDto>("headless_resolve_review", { reviewId, titleIds });
}

/**
 * 立即执行一次 Headless 自动抓取（V2 无 dry-run）。
 *
 * 不要求 `enabled` / `videoEnabled` / `cdEnabled`（显式操作），但仍受盘类型设置、输出目录、
 * 最大并发、设备租约与同盘互斥约束。`drive` 省略时使用最近一次插入记录的光驱；没有记录
 * reject `[HEADLESS_NO_DISC]`。启动成功后立即返回，后续进度/终态/弹仓由后台继续
 *（可轮询 {@link headlessStatus}）。
 */
export function headlessRunNow(
  drive: string | null = null,
): Promise<HeadlessStatusDto> {
  return invoke<HeadlessStatusDto>("headless_run_now", { drive });
}

/**
 * 取消 Headless 任务（V2：可选 `drive`）。
 *
 * - `drive = null`：取消所有等待中 / 排队中 / 待选片 / 运行中的任务；
 * - `drive = "F"`：只取消该光驱的等待 / 排队 / 待选片 / 活动任务；
 * - 没有匹配任务拒绝 `[HEADLESS_NO_ACTIVE_JOB]`。
 */
export function headlessCancel(
  drive: string | null = null,
): Promise<HeadlessStatusDto> {
  return invoke<HeadlessStatusDto>("headless_cancel", { drive });
}

/* ─── PS3 平台支持 ───────────────── */

/**
 * 只读扫描 raw ISO 文件或 PS3 游戏目录（**不访问物理光驱/不联网/不执行外部工具**）。
 *
 * - 文件：识别 `PlayStation3` 盘头 / TITLE_ID / 加密区域表，尝试读取 UDF / ISO9660 内的 `PARAM.SFO`；
 * - 目录：读 `PS3_GAME/PARAM.SFO`、`PS3_DISC.SFB` 与 ICON0/PIC0/PIC1 的路径/大小/PNG 魔数；
 * - 未识别为 PS3 时 resolve 仍成功，`platform="unknown"` 且 `error.code=PS3_PROBE_NOT_PS3`；
 *   路径非法/IO 失败才 reject。
 */
export function ps3ScanPath(path: string): Promise<PlatformScanDto> {
  return invoke<PlatformScanDto>("ps3_scan_path", { path });
}

/**
 * 读取平台支持设置、密钥目录状态和能力目录，不读密钥内容。
 */
export function platformSupportConfigGet(): Promise<PlatformSupportConfigDto> {
  return invoke<PlatformSupportConfigDto>("platform_support_config_get");
}

/**
 * 保存平台支持设置，保留磁盘上的其他扩展字段。
 *
 * 已填写的路径必须是现有目录的绝对路径，校验失败返回 `[PLATFORM_INVALID]`。
 * `rawOnly=true`（默认）时解密命令会被拒绝。保存**不会**执行任何工具或读取 `.dkey` 内容。
 */
export function platformSupportConfigSet(
  settings: PlatformSupportSettings,
): Promise<PlatformSupportConfigDto> {
  return invoke<PlatformSupportConfigDto>("platform_support_config_set", { settings });
}

export interface Ps3DecryptRequest {
  /** 前端生成的唯一任务 ID（用于进度事件与取消；不能为空）。 */
  taskId: string;
  inputPath: string;
  /** 输出目录（已存在）；后端写 `<input>.dec.iso`。 */
  outputDir: string;
  /** 留空使用内置密钥库；填写绝对路径时只使用指定文件。 */
  keyPath: string;
  /** 确认用户有权备份此光盘。 */
  confirmOwnedDisc: boolean;
}

/**
 * 解密 PS3 raw ISO 并校验 `PS3_GAME/PARAM.SFO`（仅离线匹配；可取消/进度）。
 *
 * 前置：`confirmOwnedDisc=true`；设置中 `rawOnly=false`；同名输出不存在；
 * 进度通过 {@link PLATFORM_PROGRESS_EVENT} 推送。失败/取消会删除未完成半成品。
 * 自动匹配失败会返回 PS3_KEY_PROBE 或 PS3_KEY_NOT_FOUND。密钥内容不写入日志或返回值。
 */
export function ps3DecryptIso(
  request: Ps3DecryptRequest,
): Promise<Ps3DecryptReportDto> {
  return invoke<Ps3DecryptReportDto>("ps3_decrypt_iso", {
    taskId: request.taskId,
    inputPath: request.inputPath,
    outputDir: request.outputDir,
    keyPath: request.keyPath,
    confirmOwnedDisc: request.confirmOwnedDisc,
  });
}

export interface Ps3ExportRequest {
  taskId: string;
  /** 解密后的 ISO 文件或 PS3 游戏目录。 */
  sourcePath: string;
  /** 空输出目录（不存在会被创建）；绝不覆盖已有文件。 */
  outputDir: string;
  confirmOwnedDisc: boolean;
}

/**
 * 导出 PS3 游戏文件（解密 ISO / 已解密目录 → 空输出目录；不覆盖、不脱壳 EBOOT）。
 *
 * 输出 `PS3_GAME/**`、`ps3-export-manifest.json` 和来源中已有的 `PS3_DISC.SFB`。
 * reject 码：`[PS3_LEGAL_CONFIRM_REQUIRED]` / `[PS3_EXPORT_INVALID_INPUT]` /
 * `[PS3_EXPORT_NOT_PS3_UDF]` / `[PS3_EXPORT_UNSAFE_PATH]` / `[PS3_EXPORT_CANCELLED]` /
 * `[PLATFORM_BUSY]`。
 */
export function ps3ExportGame(
  request: Ps3ExportRequest,
): Promise<Ps3ExportReportDto> {
  return invoke<Ps3ExportReportDto>("ps3_export_game", {
    taskId: request.taskId,
    sourcePath: request.sourcePath,
    outputDir: request.outputDir,
    confirmOwnedDisc: request.confirmOwnedDisc,
  });
}

export function psDiscProbe(path: string): Promise<PsDiscImageDto> {
  return invoke<PsDiscImageDto>("ps_disc_probe", { path });
}

export function psDiscWorkflowRun(
  taskId: string,
  request: PsDiscWorkflowRequest,
  dryRun: boolean,
): Promise<PsDiscWorkflowReportDto> {
  return invoke<PsDiscWorkflowReportDto>("ps_disc_workflow_run", { taskId, request, dryRun });
}

export function ps3ProbeDrive(drive: string): Promise<{ titleId: string | null; sizeBytes: number }> {
  return invoke("ps3_probe_drive", { drive });
}

export function ps3WorkflowRun(
  taskId: string,
  request: Ps3WorkflowRequest,
  dryRun: boolean,
): Promise<Ps3WorkflowReportDto> {
  return invoke<Ps3WorkflowReportDto>("ps3_workflow_run", { taskId, request, dryRun });
}

/** 请求取消当前平台任务；返回是否找到匹配任务（找到即置位取消令牌）。 */
export function ps3TaskCancel(taskId: string): Promise<boolean> {
  return invoke<boolean>("ps3_task_cancel", { taskId });
}
