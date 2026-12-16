/**
 * MakeMKV 全 CLI 前端纯逻辑（R81）：来源种类、备份阶段/结果、驱动器状态、
 * 原样命令 outcome、错误码提示、全局开关摘要与表单校验辅助。
 *
 * 约束（与 `lib/bdrip.ts`/`lib/cd.ts` 一致）：
 * - **不伪造数据**：本文件只做 label/格式化/客户端格式校验，所有结果字段来自后端；
 * - 不发起 IPC（命令封装在 `lib/ipc.ts`，页面在 `components/makemkv/*`）；
 * - 危险操作的风险确认与文案在页面层；后端 `confirmRisk` 门禁不依赖前端。
 */

import { labels, tr } from "../i18n/text.ts";
import { libreStatus } from "./driveHardware.ts";
import { isAbsoluteMediaPath } from "./mediaPaths";
import { parseErrorCode } from "./format";
import type {
  BdSourceKind,
  MakemkvBackupPhase,
  MakemkvCliDriveDto,
  MakemkvCliRawOutcome,
  MakemkvCliSettings,
  MakemkvDriveListEntryDto,
  MakemkvUnavailableFieldDto,
} from "./types";

/* ─── 来源种类（info / mkv / backup 统一）────────────────────────────────── */

export interface MakemkvSourceKindSpec {
  kind: BdSourceKind;
  label: string;
  /** 用途/限制说明（页面常驻小字）。 */
  hint: string;
  /** 来源值输入框标签。 */
  valueLabel: string;
  placeholder: string;
}

export const MAKEMKV_SOURCE_KINDS: ReadonlyArray<MakemkvSourceKindSpec> = [
  {
    kind: "disc",
    get label() { return tr("光盘（disc）"); },
    get hint() { return tr("物理光驱：填写盘符（F / F:）或 MakeMKV 索引（0–9999；9999 表示扫描全部盘位）。"); },
    get valueLabel() { return tr("盘符或 disc index"); },
    get placeholder() { return tr("例如 F 或 0"); },
  },
  {
    kind: "iso",
    get label() { return tr("ISO 镜像"); },
    get hint() { return tr("ISO 文件完整路径，不占用物理光驱。"); },
    get valueLabel() { return tr("ISO 绝对路径"); },
    get placeholder() { return tr("例如 D:\\images\\UHD_disc1.iso"); },
  },
  {
    kind: "file",
    get label() { return tr("BDMV 文件夹"); },
    get hint() { return tr("已备份的 BDMV / VIDEO_TS 目录完整路径，不占用物理光驱。"); },
    get valueLabel() { return tr("BDMV / VIDEO_TS 目录"); },
    get placeholder() { return tr("例如 D:\\Backups\\UHD_disc1"); },
  },
  {
    kind: "dev",
    get label() { return tr("设备（dev）"); },
    get hint() { return tr("系统设备名（如 F:、\\\\.\\F: 或 /dev/sr0），不能包含空白。"); },
    get valueLabel() { return tr("设备名"); },
    get placeholder() { return tr("例如 F: 或 /dev/sr0"); },
  },
];

export function makemkvSourceKindLabel(kind: BdSourceKind | string | null | undefined): string {
  const spec = MAKEMKV_SOURCE_KINDS.find((item) => item.kind === kind);
  return spec?.label ?? (kind === null || kind === undefined ? tr("未指定") : String(kind));
}

export function makemkvSourceKindSpec(kind: BdSourceKind): MakemkvSourceKindSpec {
  return (
    MAKEMKV_SOURCE_KINDS.find((item) => item.kind === kind) ?? MAKEMKV_SOURCE_KINDS[0]
  );
}

/* ─── 来源值规范化 / robot source 比对 ───────────────────────────────────── */

/** 规范化 dev 设备名（仅盘符形式 `F`/`F:` 规范为大写 `F:`；其它原样去首尾空白）。 */
export function normalizeDevDevice(value: string): string {
  const trimmed = value.trim();
  const letter = devDeviceLetter(trimmed);
  return letter === null ? trimmed : `${letter}:`;
}

/** 从 dev 设备名中解析盘符（`F` / `F:` / `\\.\F:` / `dev:F:`）；无盘符返回 null。 */
export function devDeviceLetter(value: string): string | null {
  let text = value.trim();
  if (/^dev:/i.test(text)) text = text.slice(4);
  if (text.startsWith("\\\\.\\")) text = text.slice(4);
  const match = /^([A-Za-z]):?$/.exec(text);
  return match === null ? null : match[1].toUpperCase();
}

/**
 * 根据来源种类/来源值推算后端应返回的 robot source（用于校验「结果绑定本次来源」）。
 *
 * - disc 盘符：后端先做 DRV 映射，index 未知 → 返回 null（不校验，用 `drive` 字段校验）；
 * - disc index：`disc:<index>`；
 * - iso/file：`iso:<path>` / `file:<path>`（保持输入路径，仅去首尾空白）；
 * - dev：`dev:<规范化设备名>`。
 */
export function expectedRobotSource(kind: BdSourceKind, value: string): string | null {
  const trimmed = value.trim();
  if (trimmed === "") return null;
  if (kind === "disc") {
    return /^\d+$/.test(trimmed) ? `disc:${Number(trimmed)}` : null;
  }
  if (kind === "iso") return `iso:${trimmed}`;
  if (kind === "file") return `file:${trimmed}`;
  return `dev:${normalizeDevDevice(trimmed)}`;
}

/** robot source 路径比较（大小写/正反斜杠不敏感；用于 Windows 路径来源校验）。 */
export function robotSourceMatches(expected: string, actual: string): boolean {
  const normalize = (value: string) =>
    value
      .trim()
      .replace(/\\/g, "/")
      .replace(/\/+$/, "")
      .toLowerCase();
  return normalize(expected) === normalize(actual);
}

/** 来源值客户端格式校验（只拦明显非法输入；语义由后端最终校验）。 */
export function validateSourceValue(
  kind: BdSourceKind,
  value: string,
): { ok: true; value: string } | { ok: false; message: string } {
  const trimmed = value.trim();
  if (trimmed === "") {
    return { ok: false, message: tr("请填写媒体来源。") };
  }
  if (kind === "disc") {
    if (/^\d+$/.test(trimmed)) {
      const index = Number(trimmed);
      if (!Number.isSafeInteger(index) || index > 9999) {
        return { ok: false, message: tr("disc index 必须在 0–9999 之间（9999 = 扫描全部盘位）。") };
      }
      return { ok: true, value: String(index) };
    }
    if (devDeviceLetter(trimmed) !== null) {
      return { ok: true, value: trimmed };
    }
    return { ok: false, message: tr("disc 来源只接受盘符（F / F:）或十进制 disc index（0–9999）。") };
  }
  if (kind === "iso" || kind === "file") {
    if (!isAbsoluteMediaPath(trimmed)) {
      return {
        ok: false,
        message:
          kind === "iso"
            ? tr("ISO 需为完整路径（例如 D:\\images\\disc.iso）。")
            : tr("BDMV / VIDEO_TS 目录需为完整路径（例如 D:\\Backups\\UHD_disc1）。"),
      };
    }
    return { ok: true, value: trimmed };
  }
  if (/\s/.test(trimmed)) {
    return { ok: false, message: tr("dev 设备名不能包含空白（例如 F: / \\\\.\\F: / /dev/sr0）。") };
  }
  return { ok: true, value: trimmed };
}

/* ─── 整盘备份阶段 / 结果 ───────────────────────────────────────────────── */

export const MAKEMKV_BACKUP_PHASE_LABELS: Record<MakemkvBackupPhase, string> = labels({
  starting: "准备中",
  backup: "备份中",
  hk: "HK 下载",
  warning: "警告",
  done: "完成",
  failed: "失败",
  cancelled: "已取消",
});

export function makemkvBackupPhaseLabel(phase: string | null | undefined): string {
  if (phase === null || phase === undefined) return tr("准备中");
  return MAKEMKV_BACKUP_PHASE_LABELS[phase as MakemkvBackupPhase] ?? String(phase);
}

/** 终态阶段（前端停止进度态并读取 `makemkv_backup_status.last`）。 */
export function isMakemkvBackupTerminalPhase(phase: string): boolean {
  return phase === "done" || phase === "failed" || phase === "cancelled";
}

export const MAKEMKV_BACKUP_RESULT_LABELS: Record<string, string> = labels({
  success: "完成",
  failed: "失败",
  cancelled: "已取消",
});

export function makemkvBackupResultLabel(status: string | null | undefined): string {
  if (status === null || status === undefined) return tr("未知");
  return MAKEMKV_BACKUP_RESULT_LABELS[status] ?? String(status);
}

/** 备份结果徽标样式（与 `.badge` 变体对应）。 */
export function makemkvBackupResultBadgeClass(status: string | null | undefined): string {
  if (status === "success") return "ok";
  if (status === "cancelled") return "warn";
  return "error";
}

/* ─── 隐藏 list：驱动器状态 ─────────────────────────────────────────────── */

export const MAKEMKV_VISIBLE_LABELS: Record<string, string> = labels({
  empty: "空托盘",
  tray_open: "托盘已打开",
  loaded: "有盘",
  loading: "加载中",
  not_attached: "未连接",
  unknown: "未知状态",
});

export const MAKEMKV_MEDIA_KIND_LABELS: Record<string, string> = labels({
  cd: "CD",
  dvd: "DVD",
  blu_ray: "Blu-ray",
  unknown: "未知介质",
});

export function makemkvDriveVisibleLabel(drive: MakemkvCliDriveDto): string {
  return MAKEMKV_VISIBLE_LABELS[drive.visibleLabel] ?? drive.visibleLabel;
}

export function makemkvDriveMediaLabel(drive: MakemkvCliDriveDto): string {
  if (!drive.hasDisc) return tr("无介质");
  return MAKEMKV_MEDIA_KIND_LABELS[drive.mediaKind] ?? drive.mediaKind;
}

/** 驱动器一行摘要（列表/下拉选项共用，不伪造缺失字段）。 */
export function makemkvDriveSummary(drive: MakemkvCliDriveDto): string {
  const letter = drive.driveLetter !== null ? `${drive.driveLetter}:` : drive.devicePath ?? tr("无盘符");
  const name = drive.driveName.trim() === "" ? tr("（无驱动器名）") : drive.driveName;
  return `#${drive.index} · ${letter} · ${makemkvDriveMediaLabel(drive)} · ${name}`;
}

/** 可用盘符（大写字母）列表（来源/固件选择用）。 */
export function makemkvDriveLetters(drives: MakemkvCliDriveDto[]): string[] {
  const letters: string[] = [];
  for (const drive of drives) {
    if (drive.driveLetter !== null && /^[A-Z]$/.test(drive.driveLetter) && !letters.includes(drive.driveLetter)) {
      letters.push(drive.driveLetter);
    }
  }
  return letters;
}

/* ─── f / reg / raw：outcome 与结果文案 ─────────────────────────────────── */

export const MAKEMKV_RAW_OUTCOME_LABELS: Record<MakemkvCliRawOutcome, string> = labels({
  completed: "已结束",
  timedOut: "已超时（进程已终止）",
  cancelled: "已取消（进程已终止）",
});

export function makemkvRawOutcomeLabel(outcome: string | null | undefined): string {
  if (outcome === null || outcome === undefined) return tr("未知");
  return MAKEMKV_RAW_OUTCOME_LABELS[outcome as MakemkvCliRawOutcome] ?? String(outcome);
}

export const MAKEMKV_RAW_KIND_LABELS: Record<string, string> = labels({
  firmware: "固件工具（f）",
  reg: "注册码（reg）",
  raw: "原始命令",
  driveDetails: "驱动器详情（f）",
});

export function makemkvRawKindLabel(kind: string | null | undefined): string {
  if (kind === null || kind === undefined) return tr("原样命令");
  return MAKEMKV_RAW_KIND_LABELS[kind] ?? String(kind);
}

/**
 * R87 W-RawList：已知「MakeMKV 原生非 0 退出」的 normal 例外。
 *
 * 真机 E2E（MakeMKV v2.0.0 / Windows）：raw `-r list` 以 exit -2 结束且 stderr 为
 * `Invalid command: list`，但 stdout 的 16 条 `DRV:` 行完全正常（直接运行
 * `makemkvcon64 -r list` 同样行为）——属 MakeMKV 自身行为，不是 app 缺陷。
 *
 * 约束：本函数只用于**展示层标注**（提示这是正常现象）；`exitCode` 原样保留、不对用户隐藏，
 * 也不把结果改写成成功。
 */
export function isKnownNormalMakemkvRawNonZeroExit(
  argv: readonly string[],
  exitCode: number | null | undefined,
): boolean {
  if (exitCode === null || exitCode === undefined || exitCode === 0) return false;
  const normalized = argv.map((arg) => arg.trim().toLowerCase());
  const robotMode = normalized.includes("-r") || normalized.includes("--robot");
  const listCommand = normalized.includes("list");
  return robotMode && listCommand;
}

/* ─── R130：驱动器详情（f -l + f -d <drive> --info）──────────────────────── */

/** CLI 未提供字段的统一原因文案（与后端 `CLI_UNAVAILABLE_REASON` 逐字一致）。 */
export const MAKEMKV_CLI_UNAVAILABLE_REASON = "CLI 未提供（MakeMKV GUI 内部）";

/**
 * CLI 未提供（MakeMKV GUI 内部）的字段兜底清单。
 *
 * 正常情况下应使用后端 `MakemkvDriveDetailsDto.unavailable`（唯一事实来源）；本常量只让
 * 卡片在**读取前**也能明确展示「哪些字段 CLI 给不了」，避免空白/误解。
 */
export const MAKEMKV_CLI_UNAVAILABLE_FIELDS: ReadonlyArray<MakemkvUnavailableFieldDto> = [
  { id: "highestAacsVersion", get label() { return tr("Highest AACS version（最高 AACS 版本）"); }, get reason() { return tr(MAKEMKV_CLI_UNAVAILABLE_REASON); } },
  { id: "busEncryptionFlags", get label() { return tr("Bus encryption flags（总线加密标志）"); }, get reason() { return tr(MAKEMKV_CLI_UNAVAILABLE_REASON); } },
  { id: "firmwareDate", get label() { return tr("固件日期（Firmware date）"); }, get reason() { return tr(MAKEMKV_CLI_UNAVAILABLE_REASON); } },
  { id: "discLayerCount", get label() { return tr("光盘层数（Disc layer count）"); }, get reason() { return tr(MAKEMKV_CLI_UNAVAILABLE_REASON); } },
  { id: "aacsProtectionVersion", get label() { return tr("AACS/BD+ 保护版本（AACS/BD+ protection version）"); }, get reason() { return tr(MAKEMKV_CLI_UNAVAILABLE_REASON); } },
];

/**
 * LibreDrive 状态原文 → 中文标签（未知原文**原样展示**，不猜测）。
 *
 * 输入来自后端 `info.status`（Identification SDF 实际状态）或 `info.templateStatus`
 * （Drive Specific SDF 启用模板，仅诊断）；两者不得互相冒充。
 */
export function makemkvLibreDriveStatusLabel(raw: string | null | undefined): string {
  return libreStatus(raw).label ?? tr("CLI 输出未包含");
}

/** 三态布尔展示：`true`=是 / `false`=否 / `null`=CLI 输出未包含（不猜测）。 */
export function makemkvBoolLabel(value: boolean | null | undefined): string {
  if (value === true) return tr("是");
  if (value === false) return tr("否");
  return tr("CLI 输出未包含");
}

/** 可缺失字符串字段展示（null/空白 → CLI 输出未包含）。 */
export function makemkvOptionalText(value: string | null | undefined): string {
  const trimmed = value?.trim() ?? "";
  return trimmed === "" ? tr("CLI 输出未包含") : trimmed;
}

/** `f -l` 条目一行摘要（只拼后端已有字段，不补造）。 */
export function makemkvDriveListEntryLabel(entry: MakemkvDriveListEntryDto): string {
  const head = entry.driveLetter !== null ? `${entry.driveLetter}:` : entry.devicePath;
  const identity = [entry.vendor, entry.product, entry.firmware]
    .map((part) => part?.trim() ?? "")
    .filter((part) => part !== "")
    .join(" ");
  return identity === "" ? head : `${head} · ${identity}`;
}

/** SDF 段标识 → 展示名。 */
export function makemkvSdfSectionLabel(section: string): string {
  if (section === "driveSpecific") return "Drive Specific SDF";
  if (section === "identification") return "Identification SDF";
  return section;
}

/* ─── 错误码提示（后端 reject `[CODE] 中文说明`）──────────────────────────── */

const MAKEMKV_CLI_ERROR_HINTS: Record<string, string> = labels({
  MAKEMKV_RISK_NOT_CONFIRMED:
    "风险未确认：该操作会访问/修改光驱固件或执行任意 MakeMKV 命令，请先核对命令和目标，再确认执行。",
  MAKEMKV_INVALID_ARGUMENT:
    "参数无效，请检查命令、注册码、空参数、换行或冲突选项后重试。",
  MAKEMKV_INVALID_SETTINGS:
    "设置值无效：cacheMb 为 1–4096、minlength ≤86400、bindPort 为 1–65535、bindIp 仅限 IP 地址、debug 不能含换行。",
  MAKEMKV_SETTINGS_UNAVAILABLE:
    "设置根目录不可用/写盘失败：请检查 %LOCALAPPDATA% 权限与磁盘空间；本次会话仍可按默认值运行。",
  MAKEMKV_CLI_BUSY:
    "已有 f/reg/raw/list 命令在运行：同一时间只允许一条 MakeMKV 原样命令，请等待结束或先取消。",
  MAKEMKV_NO_ACTIVE_CLI_RUN: "当前没有正在运行的原样命令，无需取消。",
  MAKEMKV_BACKUP_BUSY:
    "已有整盘备份在运行：同一时间只允许一个备份，请等待完成或先取消当前备份。",
  MAKEMKV_NO_ACTIVE_BACKUP: "当前没有正在运行的备份，无需取消。",
  MAKEMKV_INVALID_DESTINATION:
    "备份目标目录无效，请填写完整路径（如 D:\\Backups\\UHD_disc1），不存在时会自动创建。",
  MAKEMKV_INVALID_SOURCE:
    "媒体来源无效：ISO 须为存在的完整文件路径，BDMV 须为已备份的目录，dev 设备名不能含空白。",
  MAKEMKV_BACKUP_SOURCE_UNSUPPORTED:
    "整盘备份仅支持物理光盘（disc: 来源），不支持 ISO、文件夹或 dev 设备；请在「本地文件」中打开 ISO 或 BDMV 文件夹。",
  MAKEMKV_INVALID_REQUEST:
    "请求参数无效，请重新选择来源并检查高级设置。",
  MAKEMKV_MISSING:
    "未找到 MakeMKV，请前往「运行环境」确认已安装 MakeMKV ≥ v2.0.0。",
  MAKEMKV_SPAWN_FAILED:
    "无法启动 makemkvcon：请确认 MakeMKV 安装完整、未被安全软件拦截，且「运行环境」检测正常。",
  MAKEMKV_CANCELLED: "操作已取消（进程已终止；已写入的文件不会被应用删除）。",
  MAKEMKV_TIMEOUT: "MakeMKV 超过超时时间被终止：可重试或增大超时/检查光驱状态。",
  MAKEMKV_HK_UNAVAILABLE:
    "HK 在线解密密钥下载超时，任务已终止；请检查网络或代理（应用不会自动修改 hosts 或网络设置）。",
  MAKEMKV_STALLED:
    "MakeMKV 长时间无输出，已自动终止；已写入的文件已保留，可重试。",
  MAKEMKV_EXIT_FAILED:
    "makemkvcon 异常退出，请查看原始输出或诊断信息；已写入的备份文件已保留。",
  MAKEMKV_OPEN_FAILED:
    "MakeMKV 打开光盘失败：光驱可能被其它程序占用、托盘未就绪或盘片无法识别。",
  MAKEMKV_DRIVE_NOT_FOUND:
    "f -l 列表中没有该驱动器：f -l 只列出 MakeMKV 认为可访问的驱动器（该光驱可能不支持 SDF/LibreDrive，或列表为空）。请刷新光驱列表后选择列表内的盘符。",
  MAKEMKV_JOB_NOT_FOUND: "未找到对应任务，请刷新状态后重试。",
  DRIVE_BUSY:
    "光驱正被其他操作占用，请先停止占用任务（其他光驱可并行使用）。",
  DRIVE_INVALID: "盘符无效，请重新选择光驱（仅支持 A–Z）。",
  MAKEMKV_INTERNAL_ERROR: "内部错误：请重试；持续出现请复制错误原文并反馈。",
});

/** 从后端错误字符串提取 MakeMKV CLI 错误码（`[CODE] …`）。 */
export function makemkvCliErrorCode(message: string): string | null {
  return parseErrorCode(message);
}

/** 给 MakeMKV CLI 错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeMakemkvCliError(message: string): string | null {
  const code = makemkvCliErrorCode(message);
  if (code === null) return null;
  return MAKEMKV_CLI_ERROR_HINTS[code] ?? null;
}

/** 备份失败 DTO 的 `error.code` **不带方括号**（如 `MAKEMKV_EXIT_FAILED`）→ 提示文案。 */
export function describeMakemkvBackupErrorCode(code: string | null | undefined): string | null {
  if (code === null || code === undefined || code === "") return null;
  return MAKEMKV_CLI_ERROR_HINTS[code] ?? null;
}

/* ─── 全局开关设置（摘要/表单校验）──────────────────────────────────────── */

function formatBool(value: boolean | null): string {
  if (value === null) return tr("不传参");
  return value ? "true" : "false";
}

/** 全局开关摘要（设置卡片保存后/读取后展示；`不追加` = 用 MakeMKV 自身偏好）。 */
export function summarizeMakemkvSettings(settings: MakemkvCliSettings): string[] {
  return [
    `cache=${settings.cacheMb === null ? tr("不传参（默认 info 128 / mkv 1024 / backup 128）") : `${settings.cacheMb} MB`}`,
    `minlength=${settings.minlength === null ? tr("不传参") : tr("{0} 秒", settings.minlength)}`,
    `directio=${formatBool(settings.directio)}`,
    tr("noscan={0}（默认 true）", formatBool(settings.noscan)),
    `debug=${settings.debug === null ? tr("不传参") : settings.debug === "" ? tr("仅 --debug") : `--debug=${settings.debug}`}`,
    `upnp=${formatBool(settings.upnp)}`,
    `bindip=${settings.bindIp === null ? tr("不传参") : settings.bindIp}`,
    `bindport=${settings.bindPort === null ? tr("不传参") : String(settings.bindPort)}`,
    tr("backup decrypt={0}（默认 false）", formatBool(settings.decrypt)),
  ];
}

/** 解析可选整数字段（空串 → null；非法 → error 文案）。 */
export function parseOptionalInt(
  raw: string,
  label: string,
  min: number,
  max: number,
): { ok: true; value: number | null } | { ok: false; message: string } {
  const trimmed = raw.trim();
  if (trimmed === "") return { ok: true, value: null };
  if (!/^\d+$/.test(trimmed)) {
    return { ok: false, message: tr("{0} 需为整数（留空则不传）。", label) };
  }
  const value = Number(trimmed);
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    return { ok: false, message: tr("{0} 需在 {1}–{2} 之间（留空则不传）。", label, min, max) };
  }
  return { ok: true, value };
}

/** 解析可选秒数超时（UI 用秒；空串 → 默认值由调用方决定）。 */
export function parseOptionalSeconds(
  raw: string,
  label: string,
  min: number,
  max: number,
): { ok: true; value: number | null } | { ok: false; message: string } {
  return parseOptionalInt(raw, label, min, max);
}

/** 三态布尔下拉框的值（`""` = null）→ boolean | null。 */
export function parseTriStateBool(raw: string): boolean | null {
  if (raw === "true") return true;
  if (raw === "false") return false;
  return null;
}

/** boolean | null → 三态下拉框的值。 */
export function triStateBoolValue(value: boolean | null): string {
  if (value === true) return "true";
  if (value === false) return "false";
  return "";
}

/**
 * 解析 debug 三态表单：`mode` = ""（不追加）/ "on"（仅 --debug）/ "file"（--debug=<path>）。
 * 返回 `undefined` 表示校验失败（调用方出 error 文案）。
 */
export function debugFormValue(mode: string, filePath: string): string | null | undefined {
  if (mode === "") return null;
  if (mode === "on") return "";
  if (mode === "file") {
    const trimmed = filePath.trim();
    if (trimmed === "") return undefined;
    return trimmed;
  }
  return null;
}
