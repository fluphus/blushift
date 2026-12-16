/**
 * 依赖安装向导的前端纯逻辑（R37）。
 *
 * 职责：
 * - 展示用标签/错误码提示（后端错误格式 `[CODE] 中文说明`，与 SCSI 错误码同风格）；
 * - 把 `deps_status`（manifest 安装状态）与 `probe_environment`（只读环境探测）合并成
 *   向导卡片列表：mpv / Temurin JRE 8 / libbluray-j2se / libmmbd / KEYDB / cyanrip / flac
 *   来自 manifest，MakeMKV / WebView2 没有安装器流程、只展示探测结果；
 * - R48：`deps_status` 已把随离线包提供的便携依赖（`<exe>\data\deps`）合并为
 *   `source: "bundled"` + `state: "installed"`；本文件提供「已安装（离线包）」标签、
 *   就绪度与来源展示所需纯逻辑（不再让「未安装」徽标与绿色探测详情同卡矛盾）；
 * - 就绪度/部署前置条件/离线导入提示（本文件不发起 IPC，便于单独推理与复用）。
 *
 * 约束：不引入新依赖（无 dialog 插件，离线 zip 用路径输入框）。
 */

import { labels, tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { formatBytes, parseErrorCode } from "./format.ts";
import type { ProbeRow, StructuredProbeRow } from "./probe";
import type {
  ComponentInstallState,
  DepsAcquisition,
  DepsComponentDto,
  DepsComponentSource,
  DepsErrorKind,
  DepsProgressEvent,
  DepsProgressPhase,
  DepsSmokeCheck,
  DepsSmokeReport,
  DepsSmokeSeverity,
  DepsStatusDto,
  DepsTrustMode,
  DepsUpdateChannel,
  DepsUpdateDigestSource,
  DepsUpdateItem,
  DepsUpdatesDto,
  DepsUpdatesError,
  KeydbStatusDto,
  KeydbUpdateResultDto,
  VendorLinkKind,
  VendorLinksEntry,
} from "./types";

/* ─── 标签映射 ─────────────────────────────────────────────────────────── */

export const COMPONENT_INSTALL_STATE_LABELS: Record<ComponentInstallState, string> = labels({
  missing: "未安装",
  downloading: "下载中",
  verifying: "校验中",
  installed: "已安装",
  failed: "安装失败",
});

/** 安装来源 → 展示标签（R48：区分安装器安装与离线包便携依赖）。 */
export const COMPONENT_SOURCE_LABELS: Record<DepsComponentSource, string> = labels({
  installer: "安装器安装",
  bundled: "离线包（便携依赖）",
  none: "未安装",
});

/** 组件是否来自随离线包提供的便携依赖（不是安装器写 manifest 的安装）。 */
export function isBundledComponent(component: DepsComponentDto): boolean {
  return component.source === "bundled";
}

/**
 * 卡片状态徽标文案：便携依赖显示「已安装（离线包）」；上次中断优先提示。
 *
 * 与 `installStateBadgeClass` 的配色配套使用（bundled = ok 绿色）。
 */
export function componentStateLabel(component: DepsComponentDto): string {
  if (component.interrupted) return tr("上次中断");
  if (isBundledComponent(component)) return tr("已安装（离线包）");
  return COMPONENT_INSTALL_STATE_LABELS[component.state];
}

/** 卡片状态徽标配色：bundled 视为已安装（ok）；中断用 warn（与旧行为一致）。 */
export function componentStateBadgeClass(component: DepsComponentDto): string {
  if (component.interrupted) return "warn";
  if (isBundledComponent(component)) return "ok";
  return installStateBadgeClass(component.state);
}

export const ACQUISITION_LABELS: Record<DepsAcquisition, string> = labels({
  "online-archive": "在线下载（固定版本压缩包）",
  "from-archive": "随 mpv 安装包解压",
  "copy-from-user": "从 MakeMKV 目录复制",
  "remote-data": "社区数据（单独更新）",
  download: "在线下载（单文件）",
  pending: "手动安装",
});

export const PROGRESS_PHASE_LABELS: Record<DepsProgressPhase, string> = labels({
  started: "准备安装",
  downloading: "下载中",
  verifying: "校验中",
  extracting: "解压中",
  smoke: "兼容性检查",
  installing: "安装中",
  installed: "安装完成",
  failed: "安装失败",
  upToDate: "已是最新",
});

/** 只有这些阶段代表「安装仍在进行」，终态事件用于收尾。 */
export function isRunningPhase(phase: DepsProgressPhase): boolean {
  return (
    phase === "started" ||
    phase === "downloading" ||
    phase === "verifying" ||
    phase === "extracting" ||
    phase === "smoke" ||
    phase === "installing"
  );
}

/* ─── 错误码提示（后端 `[CODE] 中文说明`）──────────────────────────────── */

/** R67：可信模式 → 展示标签（依赖页徽标/详情用）。 */
export const TRUST_MODE_LABELS: Record<DepsTrustMode, string> = labels({
  pinned: "固定哈希校验",
  "user-override": "未校验（自定义文件）",
  bundled: "离线包便携依赖",
  "external-unpinned": "外部组件（不可哈希）",
  "remote-data": "社区数据（无固定哈希）",
  experimental: "实验频道（latest）",
});

/* ─── R68：更新频道 / 更新检查 ────────────────────────────────────────── */

/** 更新频道展示标签。 */
export const UPDATE_CHANNEL_LABELS: Record<DepsUpdateChannel, string> = labels({
  stable: "稳定（默认）",
  latest: "实验（latest）",
});

/**
 * 开启 latest 的风险文案（UI 二次确认必须原样展示，禁止弱化）。
 */
export const LATEST_CHANNEL_RISK_TEXT =
  "上游新版本可能破坏 BD-J 菜单、CD 抓取或光驱读取；latest 频道仅在愿意承担风险时使用。安装前会做兼容性检查（架构、版本、必需文件、压缩包安全、jar 匹配），严重失败不会启用新版本并保留原有安装，可随时「回滚到 stable」。";

/** stable 频道一句话说明。 */
export const STABLE_CHANNEL_HINT =
  "稳定频道仅安装经过校验的固定版本组件（核对大小与 SHA-256），不会自动替换。";

/** 频道是否为实验频道。 */
export function isLatestChannel(channel: DepsUpdateChannel | string | null): boolean {
  return channel === "latest";
}

/** digest 来源标签（展示用；「digest」在 UI 上统一说成「校验值」）。 */
export const DIGEST_SOURCE_LABELS: Record<DepsUpdateDigestSource, string> = labels({
  "github-asset-digest": "GitHub 资产官方校验值",
  "sha256-asset": "GitHub release 的 .sha256 校验文件",
  "adoptium-checksum": "Adoptium 官方校验值",
  none: "上游未提供（需显式确认实际校验值）",
});

/**
 * SHA256 短展示（前 12 位 + 省略号；完整值放 title）。
 *
 * R87（E2E F1）：IPC JSON 里可选字段可能是 `undefined`（历史后端 omit 字段/旧缓存），
 * 因此所有可空字段统一用 `== null` 同时覆盖 `null` 与 `undefined`。
 */
export function formatSha256Short(digest: string | null | undefined): string {
  if (digest == null || digest.length === 0) return "—";
  return digest.length > 12 ? `${digest.slice(0, 12)}…` : digest;
}

/** 更新项的状态徽标（`可更新` / `已最新` / `检查失败`）。 */
export function updateItemStatus(item: DepsUpdateItem): {
  label: string;
  badgeClass: "ok" | "warn" | "error" | "neutral";
} {
  // R87（E2E F1）：必须用 `!= null`——`item.error !== null` 会把 `undefined` 当成「有错误」。
  if (item.error != null) {
    return { label: tr("检查失败"), badgeClass: "error" };
  }
  if (item.updateAvailable) {
    return { label: tr("可更新"), badgeClass: "ok" };
  }
  return { label: tr("已最新"), badgeClass: "neutral" };
}

/** latest 安装的前置条件（频道开启 + 有可用 URL + 确有更新）；返回原因。 */
export function latestInstallAvailability(
  item: DepsUpdateItem,
  channel: DepsUpdateChannel,
): { ready: boolean; reason: string } {
  if (channel !== "latest") {
    return { ready: false, reason: tr("latest 安装需要先开启实验频道（会二次确认风险）") };
  }
  if (item.error != null) {
    return { ready: false, reason: tr("该组件本次检查失败，请重新检查更新") };
  }
  if (!item.channelEligible) {
    return { ready: false, reason: tr("该组件不支持 latest 实验频道") };
  }
  // R87（E2E F1）：`== null` 同时防 `null`/`undefined`（旧缓存/未来后端变体）。
  if (!item.updateAvailable || item.latestUrl == null || item.latestVersion == null) {
    return { ready: false, reason: tr("没有比当前固定版本更新的上游版本") };
  }
  return { ready: true, reason: "" };
}

/** 更新检查汇总（顶部文案/徽标用）。 */
export function summarizeUpdates(updates: DepsUpdatesDto | null): {
  total: number;
  updates: number;
  failed: number;
  fromCache: boolean;
} {
  const items = updates?.items ?? [];
  return {
    total: items.length,
    // R87（E2E F1）：`== null`/`!= null` 同时覆盖 `undefined`（否则 undefined 会被计入失败项）。
    updates: items.filter((item) => item.error == null && item.updateAvailable).length,
    failed: items.filter((item) => item.error != null).length,
    fromCache: updates?.fromCache ?? false,
  };
}

/** 更新检查错误类型 → 中文标签。 */
export const UPDATE_ERROR_KIND_LABELS: Record<string, string> = labels({
  network_transient: "网络中断",
  rate_limited: "上游限流",
  link_unavailable: "上游链接不可用",
  html_or_invalid_format: "疑似代理/登录页劫持",
  parse_failed: "上游格式解析失败",
  cache_stale: "展示上次缓存结果",
  settings_corrupt: "频道设置损坏已回退 stable",
});

/** 更新检查错误类型 → 可操作建议。 */
const UPDATE_ERROR_HINTS: Record<string, string> = labels({
  network_transient: "请检查网络/代理后重试；本次不影响运行环境页其它功能。",
  rate_limited:
    "GitHub/Adoptium 接口限流（匿名配额约 60 次/小时）：请稍后（约 1 小时）再检查，或配置网络代理。",
  link_unavailable: "上游可能删链/改版：请稍后重试，或改用离线安装。",
  html_or_invalid_format:
    "上游返回网页而非数据：常见于公司代理/校园网登录页，请完成网络认证后重试。",
  parse_failed: "上游接口格式可能已变更：请稍后重试，或改用离线安装（诊断信息可复制反馈）。",
  cache_stale: "以下为上次成功检查的缓存结果；联网后可点「检查更新」强制刷新。",
  settings_corrupt: "设置文件已损坏并按 stable 处理；重新切换频道即可修复。",
});

/**
 * 更新检查错误的中文标签。
 *
 * R87（E2E F1）：参数类型允许 `undefined` 并先 `error == null` 判空——调用方可能从
 * 旧缓存/omit 字段拿到 `undefined`，这里再兜一层，避免 `error.kind` 抛异常。
 */
export function updateErrorKindLabel(
  error: DepsUpdatesError | null | undefined,
): string | null {
  if (error == null) return null;
  return UPDATE_ERROR_KIND_LABELS[error.kind] ?? error.kind;
}

/** 更新检查错误的可操作建议。 */
export function describeUpdateError(
  error: DepsUpdatesError | null | undefined,
): string | null {
  if (error == null) return null;
  return UPDATE_ERROR_HINTS[error.kind] ?? null;
}

/* ─── R68：兼容性冒烟 ─────────────────────────────────────────────────── */

export const SMOKE_SEVERITY_LABELS: Record<DepsSmokeSeverity, string> = labels({
  hard: "关键检查",
  warn: "警告",
});

/** 冒烟检查项 → 展示状态（通过/硬性失败/警告）。 */
export function smokeCheckLabel(check: DepsSmokeCheck): string {
  if (check.ok) return tr("通过");
  return check.severity === "hard" ? tr("严重失败") : tr("警告");
}

/** 冒烟检查项徽标配色。 */
export function smokeCheckBadgeClass(check: DepsSmokeCheck): "ok" | "warn" | "error" {
  if (check.ok) return "ok";
  return check.severity === "hard" ? "error" : "warn";
}

/** 冒烟汇总文案（结果 toast/卡片）。 */
export function summarizeSmoke(report: DepsSmokeReport | null): string {
  if (report === null) return "";
  if (report.hardFailures.length === 0) {
    return report.warnings.length === 0
      ? tr("兼容性检查全部通过")
      : tr("兼容性检查通过（{0} 项警告）", report.warnings.length);
  }
  return tr("兼容性检查未通过：{0}", report.hardFailures.join("；"));
}

/** R68：组件是否为实验频道安装（卡片黄色「实验」徽标判定）。 */
export function isExperimentalComponent(component: DepsComponentDto): boolean {
  return component.experimental || component.trustMode === "experimental" || component.channel === "latest";
}

/** R68：实验安装的上一版本说明（回滚按钮旁文案）。 */
export function experimentalRollbackHint(component: DepsComponentDto): string | null {
  if (!isExperimentalComponent(component)) return null;
  if (component.previousVersion === null) {
    return tr("首次安装即 latest，没有可回滚的 stable 版本；可切回 stable 频道后重新安装固定版本。");
  }
  return tr("上一稳定版本：{0}（回滚不会重新下载，会直接恢复该版本目录）。", component.previousVersion);
}

/* ─── R74/R106：KEYDB 一键更新（社区数据 → 永远未校验；双写 aacs + .MakeMKV）──── */

/** KEYDB 常驻黄色徽标：社区库日更、上游无固定哈希 → 只能做结构/语义门禁，不能 SHA256 pin。 */
export const KEYDB_UNVERIFIED_BADGE = "未校验社区数据";

/** R106：`.MakeMKV` 兜底目标的独立备份名（不覆盖 MakeMKV 自己的 `KEYDB.cfg.bak`）。 */
export const KEYDB_MAKEMKV_BACKUP_FILE_NAME = "KEYDB.cfg.blushift.bak";

/**
 * R106：关于 `.MakeMKV` 同步的边界说明（KEYDB 卡片常驻）。
 *
 * 用户实测「手动把 KEYDB.cfg 放到 `.MakeMKV` 后首次 UHD 解密成功」，但因果未证实：
 * R3/R74 真机实验显示 MakeMKV 2.0.0 抓 UHD 走 LibreDrive/内置密钥、并不读取 KEYDB.cfg。
 * 因此此同步是**兼容兜底（无坏处）**，UI 不承诺它一定被 MakeMKV 使用。
 */
export const KEYDB_MAKEMKV_SYNC_EXPLAIN =
  "同步一份到 .MakeMKV 作为兼容兜底；失败仅提示警告。";

export const KEYDB_UPDATE_CONFIRM_TEXT =
  "将从社区库（fvonline）下载最新 KEYDB，自动备份现有文件后覆盖更新（无固定校验值）。";

export const KEYDB_OFFLINE_ZIP_HINT =
  "填写社区库 zip 路径（如 D:\\downloads\\keydb_eng.zip），校验通过后将备份并更新现有密钥文件。";

/** KEYDB 当前状态一句话（卡片顶部；未找到时说明标准路径）。 */
export function keydbStatusSummary(status: KeydbStatusDto | null): string {
  if (status === null) return tr("KEYDB 状态读取中…");
  if (!status.found) {
    return status.managedPath !== null
      ? tr("未找到 KEYDB.cfg（标准路径暂无文件：{0}）", status.managedPath)
      : tr("未找到 KEYDB.cfg（无法确定 %APPDATA% 标准路径）");
  }
  const parts: string[] = [];
  if (status.size !== null) parts.push(formatBytes(status.size));
  if (status.keyLines !== null) parts.push(tr("{0} 条密钥/条目行", status.keyLines));
  if (status.changeDate !== null) parts.push(tr("社区库版本 {0}", status.changeDate));
  if (status.sourceLabel !== null) parts.push(tr("来源 {0}", status.sourceLabel));
  parts.push(status.makemkvSyncEnabled ? tr("MakeMKV 同步开") : tr("MakeMKV 同步关"));
  return `KEYDB.cfg：${parts.join(" · ")}`;
}

/** R106：单个写入目标的状态中文标签（`ok`/`missing`/…）。 */
export function keydbTargetStatusLabel(status: string | null | undefined): string {
  switch (status) {
    case "ok":
      return tr("正常");
    case "missing":
      return tr("尚无文件");
    case "empty":
      return tr("文件为空");
    case "error":
      return tr("读取/路径异常");
    case "disabled":
      return tr("已关闭同步（不写入）");
    case "unavailable":
      return tr("无法确定路径");
    default:
      return tr("未知");
  }
}

/** R106：`.MakeMKV` 同步结果状态中文标签（更新结果 DTO）。 */
export function keydbMakeMkvSyncLabel(status: string | null | undefined): string {
  switch (status) {
    case "synced":
      return tr("已同步");
    case "skipped":
      return tr("未同步（开关关闭）");
    case "failed":
      return tr("同步失败（aacs 已成功）");
    case "unavailable":
      return tr("未同步（无法确定 %USERPROFILE%）");
    default:
      return "—";
  }
}

/** R106：`.MakeMKV` 目标状态一行文案（路径 + 大小 + 时间 + 状态）。 */
export function keydbMakemkvSummary(status: KeydbStatusDto | null): string | null {
  if (status === null) return null;
  const target = status.makemkv;
  if (target.path === null) return tr("无法确定 %USERPROFILE%\\.MakeMKV 路径（不会写入）");
  if (!status.makemkvSyncEnabled) return tr("同步开关已关闭（不会写入 .MakeMKV）");
  if (!target.exists) return tr("尚无文件（更新 KEYDB 时自动创建）");
  const size = target.size !== null ? formatBytes(target.size) : "—";
  const time = target.updatedAt !== null ? formatKeydbModified(target.updatedAt) : "—";
  return `${size} · ${time} · ${keydbTargetStatusLabel(target.status)}`;
}

/** KEYDB 修改时间展示（后端 UTC ISO-8601 → 本地日期时间；非法值原样返回）。 */
export function formatKeydbModified(modified: string | null): string {
  if (modified === null || modified === "") return "—";
  const date = new Date(modified);
  return Number.isNaN(date.getTime()) ? modified : date.toLocaleString(uiLanguage(), { hour12: false });
}

/** 可恢复备份一行文案（无备份返回 null）。 */
export function keydbBackupSummary(status: KeydbStatusDto | null): string | null {
  if (status === null || status.backupPath === null) return null;
  const size = status.backupSize !== null ? `（${formatBytes(status.backupSize)}）` : "";
  return tr("可恢复备份：{0}{1}", status.backupPath, size);
}

/** KEYDB 更新/恢复通道标签（结果 toast/详情）。 */
export function keydbViaLabel(via: KeydbUpdateResultDto["via"]): string {
  switch (via) {
    case "online":
      return tr("在线下载社区库");
    case "offlineZip":
      return tr("本地安装包导入");
    case "backup":
      return tr("从备份恢复");
  }
}

/** R67：结构化错误类型 → 中文标签（诊断卡片标题）。 */
export const ERROR_KIND_LABELS: Record<DepsErrorKind, string> = labels({
  network_transient: "网络中断",
  link_unavailable: "下载链接不可用",
  html_or_invalid_format: "疑似代理/登录页劫持",
  checksum_mismatch: "校验不一致",
  archive_unsafe: "压缩包不安全/无法解压",
  missing_required_files: "缺少必需文件",
  local_io: "本地磁盘读写失败",
});

/** R67：结构化错误类型 → 可操作建议（依赖页诊断卡片正文）。 */
const ERROR_KIND_HINTS: Record<DepsErrorKind, string> = labels({
  network_transient:
    "网络超时/服务器 5xx：请检查代理、防火墙或稍后重试（安装器已在同一源上自动重试）。",
  link_unavailable:
    "全部下载地址都返回 403/404/410：上游可能删链或改版。请改用「离线安装」导入对应版本的资产。",
  html_or_invalid_format:
    "服务器返回的是网页（text/html）而不是二进制资产：常见于公司代理/校园网登录页。请完成网络认证后重试。",
  checksum_mismatch:
    "文件大小/SHA256 与固定清单不一致：可能上游静默改包或本地网络被污染。安装器已自动尝试其它镜像；若全部失败，请从官方页面重新下载后离线导入。",
  archive_unsafe:
    "压缩包未通过安全校验（路径穿越/符号链接/加密条目/zip bomb 等）：出于安全约束已拒绝，请重新下载官方资产。",
  missing_required_files:
    "解压后缺少必需文件（如 libFLAC.dll / jvm.dll）：资产不完整或版本不对，请重新下载官方资产。",
  local_io:
    "本地磁盘读写失败（磁盘已满/无写入权限/路径被占用）：请检查目标磁盘空间与 %LOCALAPPDATA% 权限后重试；换镜像无效。",
});

/** 检查后端返回的结构化错误类型。 */
export function isDepsErrorKind(value: string): value is DepsErrorKind {
  return Object.prototype.hasOwnProperty.call(ERROR_KIND_LABELS, value);
}

export interface InstallDiagnostic {
  errorKind: DepsErrorKind | null;
  offline?: { path: string; sha256: string };
}

/** Only the typed response to this exact offline request can offer a confirmation. */
export function installDiagnostic(error: unknown, componentId: string, offlineZip?: string | null): InstallDiagnostic {
  if (!error || typeof error !== "object") return { errorKind: null };
  const kind = "errorKind" in error ? error.errorKind : null;
  const errorKind = typeof kind === "string" && isDepsErrorKind(kind) ? kind : null;
  const actual = "actualSha256" in error ? error.actualSha256 : null;
  const path = offlineZip?.trim();
  if (path && !requiresPinnedTool(componentId) && errorKind === "checksum_mismatch" &&
      typeof actual === "string" && /^[0-9a-f]{64}$/.test(actual)) {
    return { errorKind, offline: { path, sha256: actual } };
  }
  return { errorKind };
}

export function requiresPinnedTool(componentId: string): boolean {
  return componentId === "redumper" || componentId === "mkvtoolnix";
}

/** 结构化错误类型的界面标签（未知/无 → null）。 */
export function errorKindLabel(kind: DepsErrorKind | null): string | null {
  return kind === null ? null : ERROR_KIND_LABELS[kind];
}

/** 结构化错误类型的可操作建议（未知/无 → null）。 */
export function describeErrorKind(kind: DepsErrorKind | null): string | null {
  return kind === null ? null : ERROR_KIND_HINTS[kind];
}

/** R67：组件是否为「用户受控覆盖」安装（未校验，需常驻黄色徽标）。 */
export function isUnverifiedOverride(component: DepsComponentDto): boolean {
  return component.verified === false || component.trustMode === "user-override";
}

const DEPS_ERROR_HINTS: Record<string, string> = labels({
  UNKNOWN_COMPONENT: "未知组件，请刷新运行环境状态后重试。",
  NOT_INSTALLABLE:
    "该组件没有通用安装流程（libmmbd 走「部署」、BD-J jar 随 mpv 解压、KEYDB 走 KEYDB 卡片的一键更新/恢复）。",
  MISSING_CHECKSUM: "固定清单缺少大小/SHA256：出于安全约束拒绝安装；请改用离线安装。",
  MISSING_DOWNLOAD_URL:
    "该组件暂无可用的在线下载地址，请改用「离线安装」。",
  OFFLINE_ZIP_INVALID: "离线包路径无效，请填写存在的安装包完整路径。",
  OVERRIDE_REQUIRES_OFFLINE:
    "安全约束：自定义覆盖只能用于本地文件离线导入；在线下载不提供「跳过校验」。",
  OVERRIDE_SHA256_INVALID: "覆盖确认的 SHA256 格式非法（必须是 64 位小写十六进制）。",
  OVERRIDE_MISMATCH:
    "你确认的哈希与文件当前实际哈希不一致（文件可能已被替换）：请重新选择文件并重新确认。",
  INVALID_PE_ARCHITECTURE:
    "文件不是 64 位 Windows 程序，无法与 64 位 mpv 配合使用。",
  INSTALL_BUSY: "已有其他组件正在安装，请等待完成后再试。",
  INSTALL_IN_PROGRESS: "该组件正在安装中：请等待本次安装完成。",
  INSTALL_CANCELLED:
    "安装已按你的请求取消：临时下载/解压文件已清理，已安装版本未受影响；可随时重新安装。",
  INSTALL_NOT_RUNNING: "该组件的安装任务已经结束（成功/失败/已取消），无需再取消；状态已刷新。",
  CANCEL_NOT_SUPPORTED:
    "部署/回滚任务只做本地文件复制或目录移动，很快完成，不支持中断；请等待它结束（或刷新状态）。",
  CANCEL_UNSUPPORTED: "当前安装器未提供取消接口，无法中断安装；请等待完成（完成/失败后状态会自动刷新）。",
  NO_ACTIVE_INSTALL: "当前没有正在进行的安装任务。",
  DOWNLOAD_FAILED:
    "下载失败（网络/代理/服务器异常或 SHA256 不符）：可重试；网络不便时在「离线安装」导入与固定版本一致的安装包。",
  VERIFY_FAILED: "安装包校验失败（大小/SHA256 与固定版本不一致）：请确认下载的是对应平台和版本的官方资产。",
  EXTRACT_FAILED: "解压或安装失败：可能压缩包损坏、磁盘空间不足或文件被杀毒软件占用。",
  MANIFEST_FAILED: "依赖清单写入失败：请检查依赖目录权限与磁盘空间。",
  MISSING_REQUIRED_FILES:
    "解压后缺少必需文件，安装包可能不完整或版本不匹配，已取消安装。",
  DEPLOY_FAILED: "LibMMBD 部署失败：请确认 MakeMKV 安装完整、mpv 目录可写。",
  IO_ERROR: "本地文件读写失败：请检查磁盘空间/权限，或关闭可能占用文件的程序后重试。",
  MANIFEST_INVALID: "依赖清单损坏/版本不支持：重新安装任一组件会自动备份损坏清单并重建。",
  ENV_UNAVAILABLE: "无法确定依赖目录：请检查 %LOCALAPPDATA% 环境变量。",
  MPV_NOT_DEPLOYABLE: "未找到应用管理的 mpv：请先在向导里安装 mpv。",
  MAKEMKV_MISSING: "未找到 MakeMKV 安装：请先安装 MakeMKV（Blushift 不捆绑、不分发）。",
  LIBMMBD_SOURCE_MISSING: "MakeMKV 安装目录缺少 libmmbd64.dll：请重装/升级 MakeMKV。",
  // R68：更新频道 / latest 实验频道 / 回滚
  CHANNEL_INVALID: "未知更新频道：只允许 stable / latest。",
  CHANNEL_CONFIRM_REQUIRED:
    "开启 latest 实验频道需要二次确认：请在确认框里勾选「了解风险」后再开启。",
  SETTINGS_WRITE:
    "更新频道设置写入失败：请检查 %LOCALAPPDATA%\\Blushift 目录权限与磁盘空间。",
  LATEST_CHANNEL_DISABLED:
    "latest 安装需要先开启实验频道：请在上方「更新检查」区域切换到 latest（需二次确认风险）。",
  LATEST_NOT_ELIGIBLE: "该组件不支持 latest 实验频道（只支持 mpv / jre8 / cyanrip / flac）。",
  LATEST_UP_TO_DATE: "已安装上游最新版本，无需重复安装。",
  LATEST_INVALID_VERSION: "上游版本号含非法字符，拒绝用作安装目录（安全约束）。",
  LATEST_UPDATE_INFO_MISSING: "更新信息不完整：请重新「检查更新」后再安装。",
  LATEST_DOWNLOAD_FAILED:
    "latest 资产下载失败（网络/代理/官方校验值不符）：现有版本未被改动，可重试或改回 stable。",
  LATEST_DIGEST_MISMATCH:
    "上游资产与官方校验值不一致：已拒绝安装并保留现有版本（安全约束，不可跳过）。",
  LATEST_CONFIRM_HASH_INVALID: "确认哈希格式非法（必须是 64 位十六进制 SHA256）。",
  LATEST_CONFIRM_UNEXPECTED:
    "该资产有官方校验值：必须严格校验，不允许使用「信任本次下载」确认流程。",
  LATEST_CONFIRM_REQUIRED:
    "没有待确认的 latest 下载，请重新点击「安装 latest」后再确认。",
  LATEST_CONFIRM_MISMATCH:
    "确认的 SHA256 与文件实际哈希不一致：文件可能已被替换，已拒绝安装；请重新下载。",
  LATEST_EXTRACT_FAILED: "latest 解压或安装失败，原有版本未受影响，可重试或切回 stable。",
  LATEST_SMOKE_FAILED:
    "兼容性检查未通过，已拒绝启用新版本，原有版本保持可用。",
  LATEST_MANIFEST_FAILED: "latest 安装写依赖清单失败：请检查依赖目录权限与磁盘空间。",
  LATEST_IO: "latest 安装本地 IO 失败：请检查磁盘空间/权限或关闭占用文件的程序后重试。",
  ROLLBACK_UNKNOWN_COMPONENT: "未知组件 id：不在固定清单内，无法回滚。",
  ROLLBACK_UNAVAILABLE:
    "该组件没有可回滚的 stable 版本（不是实验安装/首次安装即 latest）：可切回 stable 频道后重新安装固定版本。",
  ROLLBACK_TARGET_MISSING:
    "上一版本目录不存在或文件缺失（可能被手动删除/杀毒隔离）：请重新安装 stable 版本。",
  ROLLBACK_IO: "回滚目录操作失败（可能被其它进程占用）：请退出占用程序后重试。",
  ROLLBACK_MANIFEST_FAILED: "回滚时依赖清单写入失败：实验版本目录已恢复，未产生不一致。",
  // R74：KEYDB 一键更新（社区数据无固定哈希；失败均不改动现有文件）
  KEYDB_ENV_UNAVAILABLE: "无法确定 %APPDATA%：请检查系统环境变量后重启应用。",
  KEYDB_OFFLINE_ZIP_INVALID:
    "离线 zip 路径无效，请填写存在的 zip 文件完整路径。",
  KEYDB_FETCH_FAILED:
    "下载社区库失败（网络/代理/截断）：可重试，或从 fvonline 页面手动下载 zip 后「从 zip 导入」。",
  KEYDB_HTTP_STATUS:
    "社区库服务器返回异常状态，可能是临时故障或限流，请稍后重试或改用离线 zip。",
  KEYDB_HTML_RESPONSE:
    "返回的是网页而不是 zip：常见于公司代理/校园网登录页，请完成网络认证后重试。",
  KEYDB_DOWNLOAD_TOO_SMALL:
    "下载内容过小（疑似截断/代理错误页）：请重试或改用离线 zip。",
  KEYDB_DOWNLOAD_TOO_LARGE:
    "内容超过 128 MiB 上限：已拒绝（防止恶意/异常响应），请从官方页面重新下载。",
  KEYDB_BAD_ZIP: "不是合法 zip：请重新下载 fvonline 社区库 zip（不要导入网页/其它文件）。",
  KEYDB_EXTRACT_FAILED:
    "zip 未通过安全校验（路径穿越/符号链接/加密条目/zip bomb）：已拒绝，请重新下载官方社区库 zip。",
  KEYDB_MISSING_ENTRY: "zip 内没有 KEYDB.cfg：只接受 fvonline 社区库 zip（仅提取该文件）。",
  KEYDB_INVALID_TEXT:
    "KEYDB 内容不是合法文本（疑似 HTML/二进制）：已拒绝，现有文件未改动。",
  KEYDB_SIZE_OUT_OF_RANGE:
    "KEYDB 大小异常（不在允许范围）：疑似截断/伪造文件，已拒绝，现有文件未改动。",
  KEYDB_TOO_FEW_KEYS:
    "合法密钥/条目行不足 1000：疑似截断/伪造文件，已拒绝且未改动现有文件。",
  KEYDB_BACKUP_FAILED:
    "备份现有 KEYDB 失败（磁盘满/权限/同名目录占用）：本次未写入，现有文件保持不变。",
  KEYDB_WRITE_FAILED:
    "写入 %APPDATA%\\aacs\\KEYDB.cfg 失败（磁盘满/权限/文件被占用）：现有文件保持不变。",
  KEYDB_BACKUP_MISSING:
    "没有可恢复的备份：请先成功执行一次「更新 KEYDB」（更新前会自动备份为 .bak）。",
  KEYDB_IO: "KEYDB 本地读写失败：请检查磁盘空间/权限后重试。",
  KEYDB_MAKEMKV_SYNC_FAILED:
    "aacs 标准路径已更新成功，但同步到 .MakeMKV 失败（可能是权限、占用或磁盘空间问题）。可稍后重试或用「更新 KEYDB」重新同步；此同步仅兼容兜底，失败不影响已成功的 aacs 更新。",
});

/** 从后端错误字符串提取稳定错误码（`[CODE] …` → `CODE`；与 SCSI/播放器共用同一解析）。 */
export function depsErrorCode(message: string): string | null {
  return parseErrorCode(message);
}

/** 给依赖错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeDepsError(message: string): string | null {
  const code = depsErrorCode(message);
  if (code === null) return null;
  return DEPS_ERROR_HINTS[code] ?? null;
}

/**
 * 是否为「安装已取消」错误（后端稳定码 `[INSTALL_CANCELLED]`）。
 *
 * 取消**不是失败**：卡片据此显示「上次安装已取消」/「安装已取消」的中性说明，
 * 而不是红色「安装失败」；磁盘上旧版本与 manifest 状态由后端如实维护。
 */
export function isCancelledInstallError(message: string | null | undefined): boolean {
  return message != null && depsErrorCode(message) === "INSTALL_CANCELLED";
}

/** `deps_cancel_install` 的取消请求是否已被安装任务接受（后端 DTO `cancelled=true`）。 */
export function cancelRequestAccepted(result: { cancelled: boolean } | null | undefined): boolean {
  return result?.cancelled === true;
}

/* ─── 卡片模型（manifest 组件 + 只探测组件合并）────────────────────────── */

/** 向导卡片：`installer` = 有 manifest 安装状态；`probe` = 只探测的外部组件。 */
export type WizardCard =
  | {
      kind: "installer";
      key: string;
      component: DepsComponentDto;
      probe: StructuredProbeRow | null;
    }
  | {
      kind: "probe";
      key: string;
      id: string;
      label: string;
      probe: StructuredProbeRow;
    };

/** 展示顺序（与依赖向导预期一致；manifest 固定清单顺序 + 外部组件）。 */
const WIZARD_ORDER: readonly string[] = [
  "mpv",
  "jre8",
  "mpv_libbluray_j2se",
  "libmmbd",
  "keydb",
  "makemkv",
  "webview2",
  "cyanrip",
  "flac",
  "redumper",
];

/** 这些组件没有安装器流程，只展示 `probe_environment` 结果。 */
const PROBE_ONLY_IDS: ReadonlySet<string> = new Set(["makemkv", "webview2"]);

/** 「必需依赖」集合：用于向导顶部就绪度（KEYDB 可选、cyanrip 待定不计入）。 */
const REQUIRED_WIZARD_IDS: ReadonlySet<string> = new Set([
  "mpv",
  "jre8",
  "mpv_libbluray_j2se",
  "libmmbd",
  "makemkv",
  "webview2",
]);

/** 只探测组件的展示说明（纯文案）。 */
export const PROBE_ONLY_NOTES: Record<string, string> = labels({
  makemkv:
    "外部软件（Blushift 不捆绑/不分发）。安装 MakeMKV 后回到本页刷新探测，再在 libmmbd 卡片点「部署 libmmbd」。",
  webview2:
    "Windows 系统运行时（Win10/11 通常已预装）。缺失时请安装 Microsoft Edge WebView2 Runtime。",
});

/** 卡片的组件 id。 */
export function cardId(card: WizardCard): string {
  return card.kind === "probe" ? card.id : card.component.id;
}

/**
 * 合并 `deps_status` 与 `probe_environment` 为向导卡片。
 *
 * - manifest 组件（mpv/jre8/jar/libmmbd/keydb/cyanrip）始终展示（即使探测缺失）；
 * - MakeMKV/WebView2 只在探测返回结构化结果时展示（旧文本形态无法可靠归类）；
 * - 未知 id 的组件保持后端顺序追加在末尾，不静默丢弃。
 */
export function buildWizardCards(
  status: DepsStatusDto | null,
  probeRows: ProbeRow[] | null,
): WizardCard[] {
  const probeById = new Map<string, StructuredProbeRow>();
  for (const row of probeRows ?? []) {
    if (row.kind === "structured") probeById.set(row.id, row);
  }
  const componentsById = new Map<string, DepsComponentDto>();
  for (const component of status?.components ?? []) {
    componentsById.set(component.id, component);
  }

  const cards: WizardCard[] = [];
  const used = new Set<string>();
  for (const id of WIZARD_ORDER) {
    used.add(id);
    const component = componentsById.get(id);
    if (component !== undefined) {
      cards.push({
        kind: "installer",
        key: id,
        component,
        probe: probeById.get(id) ?? null,
      });
      continue;
    }
    const probe = probeById.get(id);
    if (probe !== undefined && PROBE_ONLY_IDS.has(id)) {
      cards.push({ kind: "probe", key: id, id, label: probe.label, probe });
    }
  }
  for (const component of componentsById.values()) {
    if (used.has(component.id)) continue;
    used.add(component.id);
    cards.push({
      kind: "installer",
      key: component.id,
      component,
      probe: probeById.get(component.id) ?? null,
    });
  }
  for (const [id, probe] of probeById) {
    if (used.has(id) || !PROBE_ONLY_IDS.has(id)) continue;
    used.add(id);
    cards.push({ kind: "probe", key: id, id, label: probe.label, probe });
  }
  return cards;
}

/** 单张卡片是否「就绪」（安装器状态优先，其次只读探测）。 */
export function cardReady(card: WizardCard): boolean {
  if (card.kind === "probe") return card.probe.state === "ok";
  if (card.component.state === "installed") return card.component.healthy !== false;
  return card.probe?.state === "ok";
}

export interface WizardSummary {
  /** 必需组件总数（在卡片列表中实际出现的）。 */
  total: number;
  /** 就绪数。 */
  ready: number;
  /** 可选/待定组件数（不计入就绪度）。 */
  optional: number;
}

export function summarizeWizard(cards: WizardCard[]): WizardSummary {
  let total = 0;
  let ready = 0;
  let optional = 0;
  for (const card of cards) {
    if (REQUIRED_WIZARD_IDS.has(cardId(card))) {
      total += 1;
      if (cardReady(card)) ready += 1;
    } else {
      optional += 1;
    }
  }
  return { total, ready, optional };
}

/** 就绪度百分比（0..100；无可统计项时为 0）。 */
export function wizardPercent(summary: WizardSummary): number {
  if (summary.total <= 0) return 0;
  return Math.round((summary.ready / summary.total) * 100);
}

export interface DeployAvailability {
  /** 前置条件是否满足（MakeMKV 已探测到 + mpv 就绪）。 */
  ready: boolean;
  /** 不满足时的可操作说明；满足时为空串。 */
  hint: string;
}

/** LibMMBD 部署按钮的前置条件（前端预判，最终以后端错误码为准）。 */
export function libmmbdDeployAvailability(cards: WizardCard[]): DeployAvailability {
  const makemkv = cards.find((card) => cardId(card) === "makemkv");
  const mpv = cards.find((card) => cardId(card) === "mpv");
  const makemkvReady =
    makemkv !== undefined && makemkv.kind === "probe" && makemkv.probe.state === "ok";
  if (!makemkvReady) {
    return {
      ready: false,
      hint: tr("需要先安装 MakeMKV（libmmbd 从其安装目录复制，不随应用分发）"),
    };
  }
  if (mpv === undefined || !cardReady(mpv)) {
    return { ready: false, hint: tr("需要先安装 mpv（部署目标是 mpv.exe 同目录）") };
  }
  return { ready: true, hint: "" };
}

/* ─── 展示辅助 ─────────────────────────────────────────────────────────── */

/** 安装状态 → 现有 badge 变体（ok/warn/error/neutral）。 */
export function installStateBadgeClass(state: ComponentInstallState): string {
  switch (state) {
    case "installed":
      return "ok";
    case "failed":
      return "error";
    case "downloading":
    case "verifying":
      return "warn";
    case "missing":
      return "neutral";
  }
}

/** 安装/修复按钮文案（按当前状态给最合理的动作名；离线包来源不显示安装按钮）。 */
export function installActionLabel(component: DepsComponentDto): string {
  if (isBundledComponent(component)) return tr("重新检测");
  if (component.state === "installed") {
    return component.healthy === false ? tr("修复安装") : tr("重新安装");
  }
  if (component.state === "failed" || component.interrupted) return tr("重试安装");
  return tr("在线安装");
}

/** 统计 `deps_status` 里来自离线包的组件数（顶部摘要文案用）。 */
export function countBundledComponents(status: DepsStatusDto | null): number {
  return (status?.components ?? []).filter(isBundledComponent).length;
}

/** 离线 zip 导入提示（说明仍强制校验、不会删除用户文件）。 */
export function offlineZipHint(component: DepsComponentDto): string {
  const version = component.version !== null ? `v${component.version}` : tr("固定版本");
  const size = component.sizeBytes !== null ? formatBytes(component.sizeBytes) : tr("大小未知");
  return tr("需与固定资产完全一致（{0}，{1}）；仍会校验大小与 SHA256，原安装包不会被删除或移动。", version, size);
}

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(100, Math.max(0, Math.round(value * 10) / 10));
}

/** 展示用进度（live 事件优先，其次 manifest 状态；未知为 null）。 */
export function displayProgressPercent(
  component: DepsComponentDto,
  live: DepsProgressEvent | null,
): number | null {
  if (live !== null && live.percent !== null) return clampPercent(live.percent);
  if (component.state === "installed") return 100;
  if (component.progress !== null) return clampPercent(component.progress);
  return null;
}

/* ─── 非随包依赖官方获取入口（R75）────────────────────────────────────── */

/**
 * 官方链接种类中文标签（与后端 `VendorLinkKind::label()` 一致）。
 *
 * 这些链接只用于「打开官方页面 / 复制 URL」，**不触发任何下载/安装**。
 */
export const VENDOR_LINK_KIND_LABELS: Record<VendorLinkKind, string> = labels({
  vendorPage: "官方页面",
  downloadPage: "官方下载页",
  downloadUrl: "官方直链",
  checksumUrl: "官方校验文件",
});

/** 不随包分发的外部工具展示顺序（依赖页外部工具区/抓取页引导共用）。 */
export const EXTERNAL_VENDOR_IDS = ["makemkv", "webview2"] as const;
export type ExternalVendorId = (typeof EXTERNAL_VENDOR_IDS)[number];

/**
 * 不随包分发的组件/外部工具 id（依赖页卡片直接展示「不随包分发」标识 + 官方入口）。
 *
 * - `libmmbd`：从用户本机 MakeMKV 目录复制，不重分发；
 * - `keydb`：fvonline 社区数据，无固定哈希、再分发许可不明确；
 * - `makemkv` / `webview2`：外部商业软件 / 系统运行时，只有官方获取入口。
 */
export const NON_BUNDLED_IDS = ["libmmbd", "keydb", "redumper", "makemkv", "webview2"] as const;
export type NonBundledId = (typeof NON_BUNDLED_IDS)[number];

/** 卡片徽标：明确标注组件不随安装包分发。 */
export const NON_BUNDLED_BADGE = "不随包分发";

/** 组件/外部工具 id → 是否不随包分发（卡片据此显示徽标/官方入口）。 */
export function isNonBundledId(id: string): id is NonBundledId {
  return (NON_BUNDLED_IDS as readonly string[]).includes(id);
}

/** 不随包组件的来源/许可/分发边界一句话（卡片常驻；**不含 URL**）。 */
export const NON_BUNDLED_NOTES: Record<NonBundledId, string> = labels({
  redumper: "可选 PS1 / PS2 备份工具（GPL-3.0），仅安装官方固定版本的命令行程序。",
  libmmbd:
    "来源：本机 MakeMKV 安装目录；许可：MakeMKV EULA（不重分发、无固定哈希，只复制 libmmbd64.dll）。",
  keydb:
    "来源：fvonline 社区日更库；许可：社区数据（无固定哈希、再分发许可不明确），只写 %APPDATA%\\aacs。",
  makemkv:
    "外部商业软件（EULA、beta 试用 60 天、安装需管理员权限）；不随包、不自动下载/静默安装。",
  webview2:
    "Windows 系统运行时（由微软维护，Win10/11 通常已预装）；不随安装包分发。",
});

/**
 * 卡片上直接可见的官方链接种类（顺序即展示顺序；URL 全部来自 `vendor_links` 快照，
 * 本文件不硬编码任何 URL）。没有对应 link 的种类会被 `VendorLinkActions` 自动跳过。
 */
export const NON_BUNDLED_VENDOR_KINDS: Record<NonBundledId, readonly VendorLinkKind[]> = {
  libmmbd: ["vendorPage"],
  keydb: ["vendorPage", "downloadPage"],
  redumper: ["vendorPage", "downloadPage"],
  makemkv: ["vendorPage", "downloadUrl"],
  webview2: ["vendorPage"],
};

/** 官方入口按钮的无障碍前缀（如「MakeMKV」「WebView2」）。 */
export const NON_BUNDLED_VENDOR_PREFIX: Record<NonBundledId, string> = {
  libmmbd: "MakeMKV LibMMBD",
  keydb: "KEYDB",
  redumper: "redumper",
  makemkv: "MakeMKV",
  webview2: "WebView2",
};

/** 外部工具免责声明（明确「Blushift 不下载、不安装、不重分发」）。 */
export const VENDOR_LINKS_DISCLAIMER =
  "以下为第三方或系统组件，Blushift 不随包分发；请前往官网下载安装。";

export const MAKEMKV_GUIDE_TEXT =
  "MakeMKV 需自行从官网下载安装（Beta 试用 60 天），安装完成后点击「重新检测」。";

/** MakeMKV 最低可用版本（与探测层 `deps::makemkv::MIN_VERSION` 对齐，仅展示）。 */
export const MAKEMKV_MIN_VERSION = "2.0.0";

/** 在 `vendor_links` 快照里按组件/外部工具 id 查官方入口（不存在 → null）。 */
export function findVendorLinks(
  entries: VendorLinksEntry[] | null,
  componentId: string,
): VendorLinksEntry | null {
  if (entries === null) return null;
  return entries.find((entry) => entry.componentId === componentId) ?? null;
}

/** 取某组件某类官方链接 URL（没有该类链接 → null）。 */
export function vendorLinkUrl(
  entry: VendorLinksEntry | null,
  kind: VendorLinkKind,
): string | null {
  if (entry === null) return null;
  switch (kind) {
    case "vendorPage":
      return entry.vendorPage;
    case "downloadPage":
      return entry.downloadPage;
    case "downloadUrl":
      return entry.downloadUrl;
    case "checksumUrl":
      return entry.checksumUrl;
  }
}

/** 外链按钮 title（含种类与说明；没有链接时返回 null，按钮应禁用/不渲染）。 */
export function vendorLinkButtonTitle(
  entry: VendorLinksEntry | null,
  kind: VendorLinkKind,
): string | null {
  const url = vendorLinkUrl(entry, kind);
  if (url === null) return null;
  const label = VENDOR_LINK_KIND_LABELS[kind];
  if (kind === "downloadUrl") {
    return tr("打开{0}（当前版本；上游升级后可能失效，失效时请用「官方下载页」）：{1}", label, url);
  }
  return tr("打开{0}：{1}", label, url);
}

/** 复制外链按钮 title（复制成功由按钮反馈 + toast 提示）。 */
export function copyVendorLinkTitle(kind: VendorLinkKind): string {
  return tr("复制{0}链接", VENDOR_LINK_KIND_LABELS[kind]);
}

/** MakeMKV 抓取页引导所需状态（`null` = 探测结果里没有 MakeMKV 行）。 */
export type MakemkvGuideState = "missing" | "outdated" | "warn" | "ok" | null;

/** 从探测结果里取 MakeMKV 状态（`probe_environment` 结构化行；兼容旧文本形态返回 null）。 */
export function makemkvProbeState(probe: ProbeRow[] | null): MakemkvGuideState {
  if (probe === null) return null;
  for (const row of probe) {
    if (row.kind === "structured" && row.id === "makemkv") return row.state;
  }
  return null;
}

/**
 * 抓取页是否应显示「获取 MakeMKV（官方页面）」引导：
 * 只有**缺失/版本过低**才显示（Warn 说明探测到了但有问题，交给依赖页诊断，避免误报安装指引）。
 */
export function shouldGuideMakemkvInstall(probe: ProbeRow[] | null): boolean {
  const state = makemkvProbeState(probe);
  return state === "missing" || state === "outdated";
}

/** MakeMKV 状态徽标文案（抓取页/依赖页共用）。 */
export function makemkvStateLabel(state: MakemkvGuideState): string {
  switch (state) {
    case "ok":
      return tr("已安装");
    case "outdated":
      return tr("版本过低（需 ≥ v{0}）", MAKEMKV_MIN_VERSION);
    case "missing":
      return tr("未安装");
    case "warn":
      return tr("状态待确认");
    case null:
      return tr("尚未检测");
  }
}

/** WebView2 探测状态文案（依赖页外部工具区；应用已运行说明 WebView2 实际可用）。 */
export function webview2StateLabel(state: MakemkvGuideState): string {
  switch (state) {
    case "ok":
      return tr("已安装（系统运行时）");
    case "missing":
      return tr("未检测到（应用正常运行，可能是内置或其他安装方式）");
    case "outdated":
      return tr("版本较低（系统组件，建议随 Windows 更新）");
    case "warn":
      return tr("已找到但版本无法确认");
    case null:
      return tr("尚未检测");
  }
}

/** 官方链接打开失败时的可操作提示（`[VENDOR_LINK_*]`；无错误码返回 null）。 */
export function describeVendorLinkError(message: string): string | null {
  const code = parseErrorCode(message);
  if (code === null) return null;
  switch (code) {
    case "VENDOR_LINK_UNKNOWN":
      return tr("该组件没有记录这类官方链接；可先用「重新检测」刷新，或到运行环境页/官方站点手动查找。");
    case "VENDOR_LINK_BLOCKED":
      return tr("链接未通过 HTTPS/域名白名单校验，已拒绝打开（deps-lock.json 可能被篡改，请重新安装应用）。");
    case "VENDOR_LINK_OPEN_FAILED":
      return tr("无法调用系统默认浏览器；可点击旁边的「复制链接」后在浏览器中手动打开。");
    default:
      return null;
  }
}

