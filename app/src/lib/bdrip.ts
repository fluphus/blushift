/**
 * BD/DVD 抓取前端纯逻辑（R58：MakeMKV）：阶段/错误码文案、HK 横幅内容、选择默认值。
 *
 * 约束：
 * - **不伪造数据**：所有时长/大小/标题/HK 状态都来自后端；
 * - 不发起 IPC（命令封装在 `lib/ipc.ts`，页面在 `components/DiscRipPanel.tsx`）；
 * - HK 异常只给**手动** workaround 指引：应用绝不自行修改 hosts/代理/网络设置。
 */

import { labels, tr } from "../i18n/text.ts";
import { parseErrorCode } from "./format.ts";
import type {
  BdHkDownloadDto,
  BdMediaKind,
  BdRipPhase,
  BdRipResultStatus,
  BdTitleDto,
  DiscProbePhase,
  DiscTitlesDto,
  TitleThumbnailItemRequest,
  TitleThumbnailPreset,
} from "./types";

/* ─── 阶段 ─────────────────────────────────────────────────────────────── */

export const BD_PHASE_LABELS: Record<BdRipPhase, string> = labels({
  starting: "准备中",
  ripping: "抓取中",
  titleDone: "标题完成",
  hk: "HK 下载",
  warning: "警告",
  // R95：失败标题自动重试（冷却中 / 正在重抓）。
  retry: "自动重试准备",
  retrying: "自动重试中",
  // R128：抓取成功后的 SHA-256 清单阶段（非终态）。
  hashing: "生成 SHA256 清单",
  done: "完成",
  partial: "部分完成",
  error: "失败",
  cancelled: "已取消",
});

/** 终态阶段（前端据此停止进度态并读 `makemkv_rip_status.last`）。 */
export function isBdTerminalPhase(phase: BdRipPhase): boolean {
  return (
    phase === "done" || phase === "partial" || phase === "error" || phase === "cancelled"
  );
}

export function bdPhaseLabel(phase: BdRipPhase | string): string {
  return BD_PHASE_LABELS[phase as BdRipPhase] ?? String(phase);
}

/* ─── 标题探测阶段（R61：`discprobe://event`）───────────────────────────── */

export const DISC_PROBE_PHASE_LABELS: Record<DiscProbePhase, string> = labels({
  starting: "准备中",
  driveScan: "枚举光驱",
  probing: "读取标题列表",
  hk: "HK 下载",
  // R117：通用静默 watchdog / 自动静默重试（见 DiscRipPanel 进度卡片）。
  stallDetected: "静默检测",
  retrying: "自动重试",
  done: "完成",
  error: "失败",
  cancelled: "已取消",
});

/** 探测阶段标签（未知 phase 原样展示，不伪造）。 */
export function discProbePhaseLabel(phase: DiscProbePhase | string | null | undefined): string {
  if (phase === null || phase === undefined) return tr("准备中");
  return DISC_PROBE_PHASE_LABELS[phase as DiscProbePhase] ?? String(phase);
}

/** 探测终态（前端停止「已 N 秒」计时与取消按钮）。 */
export function isDiscProbeTerminalPhase(phase: DiscProbePhase | string): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

/* ─── 错误码提示（后端 reject `[CODE] 中文说明`）──────────────────────────── */

const BD_ERROR_HINTS: Record<string, string> = labels({
  MAKEMKV_MISSING:
    "未找到 MakeMKV：BD/DVD 抓取需要自行安装 MakeMKV ≥ v2.0.0。请到「运行环境」检查状态或安装后重试。",
  MAKEMKV_RIP_BUSY:
    "已有 BD/DVD 抓取任务在运行，请等待完成或取消后重试。",
  MAKEMKV_PROBE_BUSY:
    "该光驱正在读取视频列表，请等待完成或取消后重试。",
  MAKEMKV_NO_ACTIVE_PROBE: "当前没有正在进行的读取任务。",
  MAKEMKV_PROBE_NOT_FOUND:
    "未找到对应的读取任务，请刷新状态后重试。",
  MAKEMKV_NO_ACTIVE_JOB: "当前没有正在进行的抓取任务。",
  MAKEMKV_JOB_NOT_FOUND: "未找到对应的抓取任务，请刷新状态。",
  MAKEMKV_INVALID_REQUEST: "请求参数无效，请检查标题选择或来源后重试。",
  MAKEMKV_INVALID_DRIVE:
    "盘符无效，请在界面上选择光驱（仅支持 A–Z）。",
  MAKEMKV_INVALID_SOURCE:
    "媒体来源无效：ISO 须为存在的完整文件路径，文件夹须为已备份的 BDMV 或 VIDEO_TS 目录。",
  MAKEMKV_INVALID_OUTPUT_DIR: "输出目录无效，请填写完整路径（如 D:\\Rips）。",
  MAKEMKV_OUTPUT_DIR_INVALID:
    "输出目录不可用，请检查路径、磁盘空间和写入权限。",
  MAKEMKV_NO_DISC:
    "光驱中没有可识别的光盘，请放入蓝光或 DVD。",
  MAKEMKV_DRIVE_NOT_FOUND:
    "MakeMKV 未检测到该光驱，请核对盘符或改用 ISO / 文件夹来源。",
  MAKEMKV_DRIVE_AMBIGUOUS:
    "检测到多个有盘光驱，请先在上方选择要使用的光驱。",
  MAKEMKV_OPEN_FAILED:
    "MakeMKV 无法打开光盘，可能光驱正被其他程序占用、托盘未就绪或光盘无法识别。",
  MAKEMKV_TIMEOUT:
    "MakeMKV 长时间无输出，已自动终止。可能是光驱忙、盘面划伤或网络（HK）问题。",
  MAKEMKV_HK_STALLED:
    "MakeMKV 卡在在线解密密钥（HK）下载，可能被网络或代理阻断。请按页面上方指引排查或手动处理后重试（应用不会自动修改 hosts 或网络设置）。",
  MAKEMKV_HK_UNAVAILABLE:
    "HK 下载超时，任务已终止。请按页面指引检查网络或代理，或手动配置 hosts 后重试（应用不会自动修改 hosts 或网络设置）。",
  MAKEMKV_STALLED:
    "MakeMKV 长时间无响应，可能是光驱读盘或收尾等待所致。应用已自动终止并重试；若仍失败，请：① 结束残留的 makemkvcon 或重启应用；② 弹出并重插光盘，检查盘面；③ 给光驱断电重启；④ 若涉及在线解密，检查 hk.makemkv.com 的 DNS 或代理（避免解析到 198.18.x.x）；⑤ 复制错误原文与日志反馈。",
  MAKEMKV_KILL_UNCONFIRMED:
    "makemkvcon 未能在限定时间内退出，可能卡在光驱驱动层。为避免冲突，应用不会自动重试；请重启应用或给光驱断电，确认任务管理器中没有残留的 makemkvcon / makemkvcon64 后再试。",
  MAKEMKV_SALVAGED:
    "MakeMKV 已输出完整结果但退出受阻，应用已终止残留进程并保留标题列表。若后续抓取反复卡住，请重插光盘或给光驱断电后重试。",
  MAKEMKV_PARTIAL:
    "抓取部分完成：已保存的文件已保留，其余标题因超时中止。建议播放确认已有文件后，再重试剩余标题。",
  MAKEMKV_TERMINATED_AFTER_SAVE:
    "文件已保存完成，但 makemkvcon 在退出时无响应，残留进程已终止。这不影响已保存的文件，建议播放确认。",
  MAKEMKV_SPAWN_FAILED:
    "无法启动 makemkvcon：请确认 MakeMKV 安装完整、未被安全软件拦截，且「运行环境」检测正常。",
  MAKEMKV_EXIT_FAILED:
    "MakeMKV 异常退出且未生成文件，请查看错误详情；若涉及在线解密，请参考上方指引。",
  MAKEMKV_NO_OUTPUT:
    "MakeMKV 未生成任何 .mkv 文件，可能标题因时长过短或疑似假轨道被跳过，请查看诊断信息。",
  MAKEMKV_FAILED_MESSAGE:
    "MakeMKV 报告了错误，输出文件可能不完整。未完成文件已保留，请播放确认或重试该标题。",
  MAKEMKV_HASH_MANIFEST_FAILED:
    "SHA-256 清单生成失败，不影响已保存的视频文件。请检查输出目录权限和磁盘空间，或关闭清单选项后重试。",
  MAKEMKV_HASH_MANIFEST_SKIPPED:
    "未生成 SHA-256 清单（原因见下方警告），已保存的视频文件不受影响。",
  MAKEMKV_CANCELLED: "抓取已取消；已终止 MakeMKV 进程。",
  MAKEMKV_INTERNAL_ERROR: "抓取出现内部错误，请重试；若反复出现，请复制错误信息反馈。",
  DRIVE_BUSY:
    "光驱正被其他操作占用，请先停止播放或取消当前任务后重试。",
  DRIVE_INVALID: "盘符无效，请重新选择光驱（仅支持 A–Z）。",
  INVALID_DRIVE: "盘符非法：请重新选择光驱。",
});

/** 从后端错误字符串提取 BD 抓取错误码（`[CODE] …`）。 */
export function bdRipErrorCode(message: string): string | null {
  return parseErrorCode(message);
}

/** 给 BD 抓取错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeBdRipError(message: string): string | null {
  const code = bdRipErrorCode(message);
  if (code === null) return null;
  return BD_ERROR_HINTS[code] ?? null;
}

/* ─── R117/R118：标题探测「尝试/自动重试/salvage/kill 未确认」诊断 ────────── */

/**
 * `DiscTitlesDto` 的 R117/R118 探测诊断视图。
 *
 * 后端字段本身是可选（`probeAttempts` / `probeRetryRounds` / `killUnconfirmed` /
 * `salvaged`；旧后端/缓存路径可能缺省）。本视图**不补造数值**：字段缺省时保留
 * `null`，展示层显示「未知」而不是 0/false。
 */
export interface DiscProbeRetryDiagnostics {
  /** `probeAttempts`：实际 `info` 尝试次数（1 = 首轮成功/失败，未重试）。 */
  attempts: number | null;
  /** `probeRetryRounds`：自动静默重试轮数（= probeAttempts - 1）。 */
  retryRounds: number | null;
  /** `killUnconfirmed`：是否至少一次 kill 未能确认 makemkvcon 退出。 */
  killUnconfirmed: boolean | null;
  /** `salvaged`：输出完整但退出阻塞，已 kill 并回收标题列表。 */
  salvaged: boolean | null;
  /** 是否需要用户注意（kill 未确认 / salvage / 发生过自动重试）。 */
  attention: boolean;
  /** 单行摘要（缺失字段显示「未知」，不伪造 0/false）。 */
  summary: string;
  /** 可复制的完整诊断（含来源/耗时/robot 解析统计）。 */
  copyText: string;
  /** 推荐操作说明（null = 无需额外操作）。 */
  guidance: string | null;
}

/** 把可选布尔字段转成「是/否/未知」（缺省 ≠ false）。 */
function triStateLabel(value: boolean | null): string {
  if (value === null) return tr("未知");
  return value ? tr("是") : tr("否");
}

/**
 * 构造 R117/R118 探测诊断视图（纯函数；不做 IPC/不访问光驱）。
 *
 * 字段全部来自后端 `DiscTitlesDto`，缺省只显示「未知」；guidance 复用错误码文案表，
 * 保证与 `[MAKEMKV_KILL_UNCONFIRMED]` / `[MAKEMKV_SALVAGED]` 的既有提示一致。
 */
export function discProbeRetryDiagnostics(
  titles: Pick<
    DiscTitlesDto,
    | "probeAttempts"
    | "probeRetryRounds"
    | "killUnconfirmed"
    | "salvaged"
    | "source"
    | "drive"
    | "elapsedMs"
    | "cached"
    | "parser"
  >,
): DiscProbeRetryDiagnostics {
  const attempts = typeof titles.probeAttempts === "number" ? titles.probeAttempts : null;
  const retryRounds =
    typeof titles.probeRetryRounds === "number" ? titles.probeRetryRounds : null;
  const killUnconfirmed =
    typeof titles.killUnconfirmed === "boolean" ? titles.killUnconfirmed : null;
  const salvaged = typeof titles.salvaged === "boolean" ? titles.salvaged : null;
  const attemptsText = attempts === null ? tr("未知") : tr("{0} 次", attempts);
  const retryText = retryRounds === null ? tr("未知") : tr("{0} 轮", retryRounds);
  const summary =
    tr("尝试 {0} · 自动重试 {1} · ", attemptsText, retryText) +
    tr("进程终止确认 {0} · 输出完整回收 {1}", triStateLabel(killUnconfirmed), triStateLabel(salvaged));
  const attention =
    killUnconfirmed === true || salvaged === true || (retryRounds !== null && retryRounds > 0);
  const guidanceParts: string[] = [];
  if (killUnconfirmed === true) {
    guidanceParts.push(
      BD_ERROR_HINTS.MAKEMKV_KILL_UNCONFIRMED ??
        tr("makemkvcon 未能在限定时间内退出，应用不会自动重试；请重启应用或给光驱断电后再试。"),
    );
  }
  if (salvaged === true) {
    guidanceParts.push(
      BD_ERROR_HINTS.MAKEMKV_SALVAGED ??
        tr("MakeMKV 已输出完整结果但退出受阻，已终止残留进程并保留标题列表。若反复出现，请重插光盘或给光驱断电。"),
    );
  }
  if (retryRounds !== null && retryRounds > 0) {
    guidanceParts.push(
      tr("本次探测发生 {0} 轮自动静默重试（共 {1} 次尝试）；", retryRounds, attempts ?? tr("未知")) +
        tr("若反复静默，请检查盘面/光驱状态并确认没有其它程序占用该光驱。"),
    );
  }
  const copyText = [
    tr("读取诊断"),
    tr("来源：{0}", titles.source),
    tr("盘符：{0}", titles.drive === null ? tr("—（ISO/目录来源）") : `${titles.drive}:`),
    tr("耗时：{0}ms；缓存：{1}", titles.elapsedMs, titles.cached ? tr("是") : tr("否")),
    tr("探测尝试：{0}", attempts === null ? tr("未知") : tr("{0} 次", attempts)),
    tr("自动重试：{0}", retryRounds === null ? tr("未知") : tr("{0} 轮", retryRounds)),
    tr("进程终止确认：{0}", triStateLabel(killUnconfirmed)),
    tr("输出完整回收：{0}", triStateLabel(salvaged)),
    tr("输出解析：{0} 行成功，", typeof titles.parser?.parsedLines === "number" ? titles.parser.parsedLines : tr("未知")) +
      tr("{0} 行未知", typeof titles.parser?.unknownLines === "number" ? titles.parser.unknownLines : tr("未知")) +
      (titles.parser?.lastUnknown == null ? "" : tr("（最后未知行：{0}）", titles.parser.lastUnknown)),
  ].join("\n");
  return {
    attempts,
    retryRounds,
    killUnconfirmed,
    salvaged,
    attention,
    summary,
    copyText,
    guidance: guidanceParts.length > 0 ? guidanceParts.join("\n") : null,
  };
}

/* ─── R109：标题预览错误提示（复用 BD 错误表 + 预览专用码）──────────────── */

/**
 * 预览专用稳定原因码提示（前端 `lib/titlePreview.ts` 构造失败 / mpv 启动后立即退出）。
 *
 * 后端错误码（`DRIVE_BUSY`/`DRIVE_INVALID` 等）复用上方 `BD_ERROR_HINTS`。
 */
const TITLE_PREVIEW_ERROR_HINTS: Record<string, string> = labels({
  PREVIEW_MISSING_MPLS:
    "该标题缺少播放列表且不是 DVD 标题，无法直接预览。",
  PREVIEW_INVALID_DRIVE:
    "预览只接受 A–Z 光驱盘符：请重新选择光驱；无光驱时请改用 ISO / BDMV 文件夹来源。",
  PREVIEW_INVALID_SOURCE:
    "预览来源非法：ISO 镜像/BDMV 目录必须是绝对路径；dev 来源需填写设备名（如 F:）。",
  PREVIEW_EXITED:
    "mpv 启动后立即退出：该标题可能无法解码（如加密蓝光 / UHD 蓝光未部署 libmmbd），或 mpv 缺失/损坏；可到「运行环境」页确认 mpv 与 libmmbd 后重试。",
});

/**
 * R109：给「标题预览」失败信息配一句可操作提示（错误原文仍由 UI 可复制展示）。
 *
 * 优先匹配后端 `[CODE]`（复用 {@link BD_ERROR_HINTS}，如 `DRIVE_BUSY`），其次预览专用码；
 * 无错误码的 mpv 启动失败给「运行环境」页指引。无匹配返回 null。
 */
export function describeTitlePreviewError(message: string): string | null {
  const code = bdRipErrorCode(message);
  if (code !== null) return TITLE_PREVIEW_ERROR_HINTS[code] ?? BD_ERROR_HINTS[code] ?? null;
  if (message.includes("mpv")) {
    return tr("预览需要 mpv，请前往「运行环境」检查、安装或修复后重试。");
  }
  return null;
}

/* ─── R65 结果状态（以 MakeMKV 保存完成消息为主判定）───────────────────── */

/** 结果状态徽标文案（Success / Partial / Failed / Cancelled）。 */
export const BD_RESULT_STATUS_LABELS: Record<BdRipResultStatus, string> = labels({
  success: "完成",
  partial: "部分完成",
  failed: "未全部完成",
  cancelled: "已取消",
});

/** 结果状态 → 展示文案（未知状态原样展示，不伪造）。 */
export function bdResultStatusLabel(status: BdRipResultStatus | string | null | undefined): string {
  if (status === null || status === undefined) return tr("未全部完成");
  return BD_RESULT_STATUS_LABELS[status as BdRipResultStatus] ?? String(status);
}

/** 结果状态 → 徽标样式（R65：部分完成是 warning 而不是 error）。 */
export function bdResultBadgeClass(
  status: BdRipResultStatus | string | null | undefined,
): "ok" | "warn" | "error" {
  if (status === "success") return "ok";
  if (status === "partial" || status === "cancelled") return "warn";
  return "error";
}

/** `[MAKEMKV_TERMINATED_AFTER_SAVE]`：保存完成后进程被终止（成功 + 警告）。 */
export const TERMINATED_AFTER_SAVE_CODE = "[MAKEMKV_TERMINATED_AFTER_SAVE]";

/** 是否为「保存完成后进程被终止」的警告（不应被当成失败）。 */
export function isTerminatedAfterSaveWarning(warning: string): boolean {
  return warning.includes(TERMINATED_AFTER_SAVE_CODE);
}

/**
 * 成功结果的警告提示（R65：成功 + warning 必须在结果卡显式展示，不能只藏在折叠详情里）。
 *
 * 返回 null = 无警告/非成功终态（失败/部分完成由各自说明展示）。
 */
export function successWarningNote(
  status: BdRipResultStatus | string | null | undefined,
  warnings: readonly string[],
): string | null {
  if (status !== "success" || warnings.length === 0) return null;
  const first = warnings[0];
  const suffix = warnings.length > 1 ? tr("（共 {0} 条警告，详情见下方）", warnings.length) : "";
  return tr("抓取已完成，但有警告：{0}{1}", first, suffix);
}

/* ─── 展示格式化 ───────────────────────────────────────────────────────── */

export const BD_MEDIA_KIND_LABELS: Record<BdMediaKind, string> = labels({
  cd: "CD",
  dvd: "DVD",
  blu_ray: "Blu-ray / UHD 蓝光",
  unknown: "未识别",
});

export function bdMediaKindLabel(kind: BdMediaKind | string): string {
  return BD_MEDIA_KIND_LABELS[kind as BdMediaKind] ?? String(kind);
}

/** 标题大小展示：MakeMKV 文本优先，其次字节格式化，都没有为「未知」。 */
export function titleSizeLabel(title: BdTitleDto): string {
  if (title.sizeString !== null && title.sizeString !== "") return title.sizeString;
  if (title.sizeBytes !== null) {
    const bytes = title.sizeBytes;
    if (bytes >= 1024 ** 4) return `${(bytes / 1024 ** 4).toFixed(2)} TiB`;
    if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
    if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`;
    return `${bytes} B`;
  }
  return tr("未知");
}

/** 标题流摘要（如 `视频 1 · 音频 4 · 字幕 8`）。 */
export function titleStreamsLabel(title: BdTitleDto): string {
  return tr("视频 {0} · 音频 {1} · 字幕 {2}", title.videoStreams, title.audioStreams, title.subtitleStreams);
}

/** 标题名兜底文案。 */
export function titleNameLabel(title: BdTitleDto): string {
  if (title.name !== null && title.name.trim() !== "") return title.name;
  return tr("标题 #{0}", title.id);
}

/** 假轨道徽标文案。 */
export function fakeBadgeLabel(title: BdTitleDto): string {
  return title.suspectedFake ? tr("疑似假轨道") : "";
}

/** 源 playlist 展示（原始串优先，其次编号）。 */
export function titleMplsLabel(title: BdTitleDto): string {
  if (title.sourceMplsRaw !== null && title.sourceMplsRaw !== "") return title.sourceMplsRaw;
  if (title.sourceMpls !== null) return `${String(title.sourceMpls).padStart(5, "0")}.mpls`;
  return tr("未知");
}

/** 耗时毫秒 → `mm:ss` / `h:mm:ss`。 */
export function formatElapsedMs(milliseconds: number): string {
  if (!Number.isFinite(milliseconds) || milliseconds < 0) return "0:00";
  const total = Math.round(milliseconds / 1000);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
  }
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

/* ─── 默认选择（产品策略：默认勾选正片，假轨道永不默认勾选）──────────────── */

/** 正片判定阈值（秒）：≥10 分钟的标题默认视为正片候选。 */
export const BD_FEATURE_MIN_SECONDS = 600;

/** 默认选择和两个快捷按钮共用同一候选集。相同时长取较小的编号。 */
export function titleChoices(titles: readonly BdTitleDto[]) {
  let longest: BdTitleDto | null = null;
  const features: number[] = [];
  for (const title of titles) {
    const seconds = title.durationSeconds;
    if (title.suspectedFake || seconds === null || !Number.isFinite(seconds) || seconds <= 0) continue;
    if (seconds >= BD_FEATURE_MIN_SECONDS) features.push(title.id);
    if (!longest || seconds > (longest.durationSeconds ?? 0) ||
        (seconds === longest.durationSeconds && title.id < longest.id)) {
      longest = title;
    }
  }
  return { longest, features };
}

export function defaultSelectedTitleIds(
  titles: readonly BdTitleDto[], similarLongTitles?: number, guide?: DiscTitlesDto["guide"],
): number[] {
  if (similarLongTitles) return [];
  if (guide) {
    const allowed = new Set(titles.filter((item) => !item.suspectedFake).map((item) => item.id));
    return [...new Set(guide.recommendedIds.filter((id) => allowed.has(id)))];
  }
  const { longest, features } = titleChoices(titles);
  return features.length || !longest ? features : [longest.id];
}

/* ─── HK 横幅 ──────────────────────────────────────────────────────────── */

export type HkBannerKind = "stalled" | "failed" | "downloading";

export interface HkBannerModel {
  kind: HkBannerKind;
  /** 横幅标题（如「HK 下载停滞」）。 */
  title: string;
  /** 由稳定状态生成的本地化说明。 */
  message: string;
  /** 已静默秒数（stalled 时）。 */
  silentSeconds: number | null;
  /** 引擎诊断和 MakeMKV 原始消息，仅用于展开查看。 */
  rawMessage: string | null;
  /** 手动 workaround 片段（供复制；null = 无需展示）。 */
  workaround: string | null;
  /** 是否建议展示「操作步骤」（stalled/failed 才展示）。 */
  actionable: boolean;
}

/**
 * 由 HK 状态构造横幅；无需提示（未尝试/已成功）返回 null。
 *
 * 文案明确「应用不会自动改 hosts/网络」，只给手动步骤。
 */
export function hkBannerModel(hk: BdHkDownloadDto): HkBannerModel | null {
  if (!hk.attempted) return null;
  const rawMessage = [hk.guidance, hk.message].filter(Boolean).join("\n") || null;
  if (hk.stalled) {
    return {
      kind: "stalled",
      title: tr("HK 下载停滞（MakeMKV 在线解密密钥）"),
      message: tr("MakeMKV 正在下载最新 HK 但长时间没有任何进展，很可能被网络/代理阻断。"),
      silentSeconds: hk.silentSeconds,
      rawMessage,
      workaround: hk.workaroundHosts,
      actionable: true,
    };
  }
  if (hk.failed) {
    return {
      kind: "failed",
      title: tr("HK 自动下载失败/被禁用"),
      message: tr("MakeMKV 报告自动下载 HK 失败或已禁用；通常可继续抓取，但可能影响 AACS2 / UHD 蓝光解密。若失败可参考下方手动方案。"),
      silentSeconds: null,
      rawMessage,
      workaround: hk.workaroundHosts,
      actionable: true,
    };
  }
  if (hk.downloading) {
    return {
      kind: "downloading",
      title: tr("正在下载 HK（在线解密密钥）"),
      message: tr("MakeMKV 已发起 HK 下载；若长时间没有任何进展，页面会标记「HK 下载停滞」并给出排查指引。"),
      silentSeconds: null,
      rawMessage,
      workaround: null,
      actionable: false,
    };
  }
  return null;
}

/** HK 手动 workaround 说明行（供横幅展示；操作需用户自行完成）。 */
export const HK_MANUAL_STEPS: readonly string[] = [
  "如果还在抓取，请先取消。关闭其他正在使用光驱的播放器或抓取工具。",
  "检查网络和代理设置。如果 hk.makemkv.com 解析到 198.18.x.x，makemkvcon 可能一直无响应。",
  "如果仍无响应，可先关闭 Blushift，再用下方内容临时修改 hosts。重试后请恢复原文件。",
  "Blushift 不会自动修改 hosts、代理或其他网络设置。",
];

/* ─── 通用停滞横幅（R64：与 HK 无关的「无任何新输出」）────────────────── */

export interface StallBannerModel {
  /** 横幅标题。 */
  title: string;
  /** 由停滞状态生成的本地化说明。 */
  message: string;
  autoKillNote: string;
}

/**
 * 由「通用停滞」事件构造横幅（R64）。
 *
 * 与 HK 横幅区分：通用停滞**不展示 hosts workaround**（不是 HK 网络问题），只提示
 * 光驱/内核/盘面排查与「可随时取消」；达到 `hkFailTimeout`（默认 120s）后后端会
 * 主动 kill 并以 `[MAKEMKV_STALLED]` 结束（不会挂到 600s 空闲超时）。
 *
 * @param input.silentSeconds 后端给出的已静默秒数。
 * @param input.hkFailTimeoutSeconds 自动终止阈值（0/null = 用户已关闭主动失败）。
 */
export function genericStallBannerModel(input: {
  silentSeconds: number | null;
  hkFailTimeoutSeconds?: number | null;
}): StallBannerModel {
  const timeout =
    input.hkFailTimeoutSeconds !== null &&
    input.hkFailTimeoutSeconds !== undefined &&
    input.hkFailTimeoutSeconds > 0
      ? input.hkFailTimeoutSeconds
      : null;
  return {
    title: input.silentSeconds === null
      ? tr("MakeMKV 暂无新进度")
      : tr("MakeMKV 已有 {0} 秒没有新进度", input.silentSeconds),
    message: tr("光驱可能正在重读。可以继续等待或随时停止，已保存的文件会保留。"),
    autoKillNote: timeout !== null
      ? tr("连续 {0} 秒没有新进度时，任务会自动停止。", timeout)
      : tr("此任务已关闭自动停止。"),
  };
}

/**
 * hosts fail-fast 片段（与后端 `HOSTS_WORKAROUND` 同文案；**仅展示/复制，绝不自动应用**）。
 *
 * R63 Major 8：实时 HK 停滞/`[MAKEMKV_HK_STALLED]` 横幅也要能展示可复制片段，旧实现实时
 * 事件构造的 HK 对象 `workaroundHosts: null` 与错误文案「请按页面上方横幅」矛盾。
 */
export const HK_HOSTS_WORKAROUND: string =
  "# 临时 workaround（需要管理员权限编辑 C:\\Windows\\System32\\drivers\\etc\\hosts；完成/重试后请恢复原文件）\r\n" +
  "127.0.0.1 hk.makemkv.com\r\n" +
  "127.0.0.1 download.makemkv.com";

/** 字节数格式化（产物大小展示；`null` → 「未知」）。 */
export function formatBytesLabel(bytes: number | null): string {
  if (bytes === null || !Number.isFinite(bytes) || bytes < 0) return tr("未知");
  if (bytes >= 1024 ** 4) return `${(bytes / 1024 ** 4).toFixed(2)} TiB`;
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

/** 结果/错误中的 HK 片段（结果页展示）。 */
export function resultHkNote(hk: BdHkDownloadDto): string | null {
  if (hk.stalled) return tr("抓取期间 HK 下载曾停滞（见上方横幅）。");
  if (hk.failed) return tr("MakeMKV 报告 HK 自动下载失败/被禁用（可能影响 AACS2/UHD 蓝光解密）。");
  if (hk.downloading) return tr("抓取结束时 HK 仍在下载。");
  return null;
}

/* ═══ R110：光盘页逐轨画面缩略图（纯逻辑/展示 helper）══════════════════════ */

/** 本机固定盘空闲补图上限，每个标题仅取默认单帧。 */
export const THUMBNAIL_AUTO_MAX_TITLES = 2;
/** 可疑标题筛选仅供手动比对。 */
const THUMBNAIL_SUSPICIOUS_LIMIT = 8;
/** 可疑长轨三帧时间点（占标题时长比例；与后端常量一致，前端算绝对秒）。 */
export const THUMBNAIL_SUSPICIOUS_FRACTIONS: readonly number[] = [0.2, 0.5, 0.8];
/** dHash 相似判定阈值（64 位汉明距离；越小越相似）。 */
export const THUMBNAIL_DHASH_SIMILAR_THRESHOLD = 6;
/** 默认抽帧时间点比例（与后端 `DEFAULT_POSITION_FRACTION` 一致：25%）。 */
export const THUMBNAIL_DEFAULT_FRACTION = 0.25;
/** 时长未知时的默认抽帧秒数（与后端回退值一致）。 */
export const THUMBNAIL_DEFAULT_FALLBACK_SECONDS = 10;
/** 一次批次最多帧数（与后端 `MAX_FRAMES_PER_BATCH` 对应；前端按此分批）。 */
export const THUMBNAIL_MAX_FRAMES_PER_BATCH = 120;
/** 一次批次最多标题数（与后端 `MAX_ITEMS_PER_BATCH` 对应）。 */
export const THUMBNAIL_MAX_ITEMS_PER_BATCH = 40;

/** 抽帧时间点预设（首帧/10s/25%/50%/80%）。 */
export interface ThumbnailPresetSpec {
  id: TitleThumbnailPreset;
  label: string;
  /** 固定秒数（首帧 0 / 10s）；null = 按时长比例计算。 */
  seconds: number | null;
  /** 占标题时长比例（seconds 非 null 时忽略）。 */
  fraction: number | null;
  hint: string;
}

export const THUMBNAIL_PRESETS: readonly ThumbnailPresetSpec[] = [
  { id: "first", get label() { return tr("首帧"); }, seconds: 0, fraction: null, get hint() { return tr("标题起始画面（可能是黑屏/logo）"); } },
  { id: "ten", get label() { return tr("10 秒"); }, seconds: 10, fraction: null, get hint() { return tr("固定第 10 秒"); } },
  { id: "p25", label: "25%", seconds: null, fraction: 0.25, get hint() { return tr("默认时间点：标题 25% 处（识别正片/花絮）"); } },
  { id: "p50", label: "50%", seconds: null, fraction: 0.5, get hint() { return tr("标题中点"); } },
  { id: "p80", label: "80%", seconds: null, fraction: 0.8, get hint() { return tr("标题后段（与 20% 组合检测菜单循环）"); } },
];

/** 预设 → 绝对秒数；比例预设且时长未知时返回 null（调用方禁用该预设）。 */
export function thumbnailPresetSeconds(
  preset: TitleThumbnailPreset,
  durationSeconds: number | null | undefined,
): number | null {
  const spec = THUMBNAIL_PRESETS.find((item) => item.id === preset);
  if (spec === undefined) return null;
  if (spec.seconds !== null) return spec.seconds;
  if (
    durationSeconds === null ||
    durationSeconds === undefined ||
    !Number.isFinite(durationSeconds) ||
    durationSeconds <= 0
  ) {
    return null;
  }
  const fraction = spec.fraction ?? THUMBNAIL_DEFAULT_FRACTION;
  return Math.max(0, Math.min(durationSeconds - 1, Math.round(durationSeconds * fraction)));
}

/** 默认时间点（25%）；时长未知回退 10s（与后端一致，用于 tooltip/进度文案）。 */
export function defaultThumbnailPositionSeconds(
  durationSeconds: number | null | undefined,
): number {
  if (
    durationSeconds === null ||
    durationSeconds === undefined ||
    !Number.isFinite(durationSeconds) ||
    durationSeconds <= 0
  ) {
    return THUMBNAIL_DEFAULT_FALLBACK_SECONDS;
  }
  return Math.max(0, Math.min(durationSeconds - 1, Math.round(durationSeconds * THUMBNAIL_DEFAULT_FRACTION)));
}

/** 三帧检测的绝对时间点（20%/50%/80%）；时长未知返回空数组（无法安全计算）。 */
export function suspiciousFrameSeconds(
  durationSeconds: number | null | undefined,
): number[] {
  if (
    durationSeconds === null ||
    durationSeconds === undefined ||
    !Number.isFinite(durationSeconds) ||
    durationSeconds <= 0
  ) {
    return [];
  }
  const positions = THUMBNAIL_SUSPICIOUS_FRACTIONS.map((fraction) =>
    Math.min(Math.floor(durationSeconds) - 1, Math.round(durationSeconds * fraction)),
  );
  return new Set(positions).size === 3 ? positions : [];
}

/**
 * 标题是否可以安全抽帧：蓝光必须来自 MakeMKV 的 `sourceMpls`（否则无法映射 mpv playlist，
 * 拒绝猜测）；DVD 用 title id 即可。媒体类型未知时按蓝光处理（保守）。
 *
 * @param mediaKind `titles.disc.mediaKind`。
 */
export function isThumbnailCapableTitle(
  title: BdTitleDto,
  mediaKind: BdMediaKind | string,
): boolean {
  const { id, sourceMpls, durationSeconds } = title;
  if (!Number.isInteger(id) || id < 0 || id > 9999) return false;
  if (durationSeconds != null && (!Number.isInteger(durationSeconds) || durationSeconds < 0 || durationSeconds > 144000)) return false;
  if (mediaKind === "dvd") return id <= 99 && sourceMpls == null;
  return (mediaKind === "blu_ray" || mediaKind === "unknown") &&
    sourceMpls != null && Number.isInteger(sourceMpls) && sourceMpls >= 0 && sourceMpls <= 99999;
}

/** 可选抽帧标题（过滤掉无法安全映射的行；按钮/自动队列都基于它）。 */
export function thumbnailCapableTitles(
  titles: readonly BdTitleDto[],
  mediaKind: BdMediaKind | string,
): BdTitleDto[] {
  return titles.filter((title) => isThumbnailCapableTitle(title, mediaKind));
}

/** 可疑长轨筛选结果。 */
export interface SuspiciousTitleSelection {
  /** 可疑候选（按时长降序；最多 `limit` 个）。 */
  candidates: BdTitleDto[];
  /** 是否存在超出上限的候选（UI 提示手动「生成全部」）。 */
  overflow: boolean;
  /** 判定依据说明（tooltip/报告用）。 */
  reason: string;
}

/**
 * 选出「需要三帧比对」的可疑长轨：
 * 1. **明显偏长**：时长 ≥ 全盘中位数的 1.5 倍（正片/合并 playlist 常见）；
 * 2. **时长相近**：与另一标题时长相差 ≤3%（playlist 混淆/菜单循环的典型特征）；
 * 3. MakeMKV 已判定为疑似假轨的标题也纳入（用户需要画面确认）。
 *
 * 只统计有时长的标题；排序：可疑度（时长降序）→ id 升序；最多 `limit` 个。
 */
export function selectSuspiciousTitles(
  titles: readonly BdTitleDto[],
  limit: number = THUMBNAIL_SUSPICIOUS_LIMIT,
): SuspiciousTitleSelection {
  const timed = titles
    .map((title) => ({ title, duration: title.durationSeconds ?? 0 }))
    .filter(({ duration }) => Number.isFinite(duration) && duration > 0)
    .sort((left, right) => left.duration - right.duration);
  if (timed.length === 0) {
    return { candidates: [], overflow: false, reason: tr("缺少视频时长，无法自动抽取画面。") };
  }
  const middle = Math.floor(timed.length / 2);
  const median = (timed[middle].duration + timed[Math.floor((timed.length - 1) / 2)].duration) / 2;
  const longThreshold = Math.max(60, median * 1.5);
  // 排序后只需检查相邻时长。用较长者作分母，保证成对入选。
  const near = (a: number, b?: number) =>
    b !== undefined && Math.min(a, b) >= 120 && Math.abs(a - b) <= Math.max(a, b) * 0.03;
  const selected = timed
    .filter(({ title, duration }, i) => {
      if (suspiciousFrameSeconds(duration).length !== 3) return false;
      return title.suspectedFake || duration >= longThreshold ||
        near(duration, timed[i - 1]?.duration) || near(duration, timed[i + 1]?.duration);
    })
    .map((entry) => entry.title)
    .sort((left, right) => {
      const byDuration = (right.durationSeconds ?? 0) - (left.durationSeconds ?? 0);
      return byDuration !== 0 ? byDuration : left.id - right.id;
    });
  const overflow = selected.length > limit;
  const candidates = selected.slice(0, limit);
  const reasons: string[] = [];
  if (candidates.length > 0) {
    reasons.push(tr("中位时长 {0}，明显偏长阈值 ≥{1}", formatElapsedMs(median * 1000), formatElapsedMs(longThreshold * 1000)));
    if (candidates.some((title) => title.suspectedFake)) reasons.push(tr("含 MakeMKV 疑似假轨"));
    reasons.push(tr("三帧比对 20%/50%/80%"));
  }
  return {
    candidates,
    overflow,
    reason:
      candidates.length === 0
        ? tr("未发现明显可疑长轨（中位时长 {0}）；可手动生成全部缩略图。", formatElapsedMs(median * 1000))
        : reasons.join("；"),
  };
}

/** 前端判定 UHD 提示（后端只用于 LibMMBD 预检，不是加密/解密权威判定）。 */
export function looksLikeUhd(titles: readonly BdTitleDto[]): boolean {
  return titles.some((title) => {
    const resolution = title.videoResolution ?? "";
    if (/(3840|4096)\s*[x×]/i.test(resolution) || /2160|4k/i.test(resolution)) return true;
    return false;
  });
}

/** 构造单标题抽帧请求项（`positionsSeconds` 空数组 = 后端默认 25%）。 */
export function toThumbnailItem(
  title: BdTitleDto,
  positions: readonly number[] = [],
): TitleThumbnailItemRequest {
  return {
    titleId: title.id,
    sourceMpls: title.sourceMpls,
    durationSeconds: title.durationSeconds,
    positionsSeconds: [...positions],
  };
}

/** 三帧相似度比较结果（前端 canvas dHash；不依赖后端图像解码库）。 */
export interface ThumbnailSimilarityResult {
  /** 三帧是否几乎一致（所有两两汉明距离 ≤ 阈值）。 */
  similar: boolean;
  /** 两两汉明距离（0..64）。 */
  hammingDistances: number[];
  /** 最大汉明距离。 */
  maxHamming: number;
  /** 参与比较的帧数。 */
  frames: number;
}

/** 加载 dataURL 图片（失败返回 null，不抛异常）。 */
function loadImage(dataUrl: string): Promise<HTMLImageElement | null> {
  return new Promise((resolve) => {
    const image = new Image();
    image.onload = () => resolve(image);
    image.onerror = () => resolve(null);
    image.src = dataUrl;
  });
}

/** 9×8 亮度缩略图保留绝对亮度，dHash 只保留水平方向的明暗关系。 */
function fingerprint(pixels: Uint8ClampedArray) {
  if (pixels.length !== 9 * 8 * 4) return null;
  const luma: number[] = [];
  let hash = 0n;
  for (let i = 0; i < pixels.length; i += 4) {
    const value = (54 * pixels[i] + 183 * pixels[i + 1] + 19 * pixels[i + 2]) / 256;
    if (luma.length % 9 !== 0) {
      hash = (hash << 1n) | (luma[luma.length - 1] > value ? 1n : 0n);
    }
    luma.push(value);
  }
  // 黑场、纯色和低对比度画面不足以判断内容是否重复。
  if (Math.max(...luma) - Math.min(...luma) < 16) return null;
  return { hash, luma };
}

async function thumbnailPixels(dataUrl: string) {
  try {
    const image = await loadImage(dataUrl);
    if (!image) return null;
    const canvas = document.createElement("canvas");
    canvas.width = 9;
    canvas.height = 8;
    const context = canvas.getContext("2d", { willReadFrequently: true });
    if (!context) return null;
    context.drawImage(image, 0, 0, 9, 8);
    return context.getImageData(0, 0, 9, 8).data;
  } catch {
    return null;
  }
}

/** 两个 dHash 的汉明距离（0 相同 … 64 完全不同）。 */
export function hammingDistance(left: bigint, right: bigint): number {
  let value = left ^ right;
  let count = 0;
  while (value > 0n) {
    count += Number(value & 1n);
    value >>= 1n;
  }
  return count;
}

/** 相似画面仅供预览参考，不参与标题的勾选或排除。 */
export function compareThumbnailPixels(
  frames: readonly (Uint8ClampedArray | null)[],
): ThumbnailSimilarityResult | null {
  if (frames.length !== 3) return null;
  const [a, b, c] = frames.map((pixels) => pixels && fingerprint(pixels));
  if (!a || !b || !c) return null;
  const pairs = [[a, b], [a, c], [b, c]];
  const distances = pairs.map(([left, right]) => hammingDistance(left.hash, right.hash));
  const maxHamming = Math.max(...distances);
  // 相同方向的渐变也可能具有完全相同的哈希。再限制每对的平均亮度差。
  const similar = maxHamming <= THUMBNAIL_DHASH_SIMILAR_THRESHOLD && pairs.every(([left, right]) => {
    const difference = left.luma.reduce((sum, value, i) => sum + Math.abs(value - right.luma[i]), 0);
    return difference / left.luma.length <= 12;
  });
  return { similar, hammingDistances: distances, maxHamming, frames: frames.length };
}

export async function compareThumbnailFrames(
  frames: readonly { position: number; dataUrl: string }[],
): Promise<ThumbnailSimilarityResult | null> {
  if (frames.length !== 3 || new Set(frames.map((f) => f.position)).size !== 3) return null;
  return compareThumbnailPixels(await Promise.all(frames.map((f) => thumbnailPixels(f.dataUrl))));
}

/** 缩略图相关错误码提示（`[CODE] …`；无码/未知返回 null）。 */
const THUMBNAIL_ERROR_HINTS: Record<string, string> = labels({
  THUMBNAIL_INVALID_REQUEST: "缩略图请求参数无效，请重新读取视频列表后重试。",
  THUMBNAIL_BUSY: "已有缩略图任务在运行，请等待完成或取消后重试。",
  THUMBNAIL_MPV_MISSING:
    "未找到可用的 mpv，请前往「运行环境」检查 mpv 状态。",
  THUMBNAIL_LIBMMBD_MISSING:
    "UHD 蓝光抽帧需要 libmmbd（MakeMKV 的 libmmbd64.dll），请前往「运行环境」部署后重试。",
  THUMBNAIL_SESSION_FAILED: "mpv 抽帧会话启动失败：请确认 mpv 可用、盘片可读后重试。",
  THUMBNAIL_LOAD_FAILED: "标题加载失败：可能 playlist 无效/盘片读取失败；不影响其它标题。",
  THUMBNAIL_LOAD_TIMEOUT:
    "标题加载超时：UHD 蓝光或加密盘首帧可能需要 10–60s 完成 AACS / libmmbd 初始化。若持续失败，请确认 libmmbd 已部署且光盘可读，并复制错误信息反馈。",
  THUMBNAIL_CAPTURE_FAILED:
    "截图失败，请换个时间点重试；若持续失败，请复制错误信息反馈。",
  THUMBNAIL_TIMEOUT: "抽帧超时：请检查光驱与光盘状态，或减少单次生成数量后重试。",
  THUMBNAIL_NO_OUTPUT: "mpv 没有输出画面：该时间点可能无视频画面（可能是空标题/纯音频）。",
  THUMBNAIL_TOO_LARGE: "截图超过 200KB 上限：请重试；持续出现请复制错误反馈。",
  THUMBNAIL_IO_FAILED: "本地缓存/临时目录写入失败：请检查磁盘空间与权限。",
  THUMBNAIL_NO_ACTIVE_BATCH: "当前没有活动的缩略图批次。",
  DRIVE_BUSY:
    "光驱正被其他任务占用，缩略图生成将暂停，结束后自动继续；也可取消后重试。",
  DRIVE_INVALID: "盘符非法：请重新选择光驱。",
});

/** 给缩略图错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeThumbnailError(message: string): string | null {
  const code = bdRipErrorCode(message);
  if (code === null) return null;
  return THUMBNAIL_ERROR_HINTS[code] ?? null;
}

/** 仅按后端 SEEK_SETTLE 估算固定等待，读取和定位时间随来源变化。 */
export function thumbnailEstimateText(titleCount: number, framesPerTitle: number): string {
  const frames = Math.max(1, titleCount * Math.max(1, framesPerTitle));
  const settleSeconds = Number((frames * 1.2).toFixed(1));
  return tr("新抽取 {0} 帧需要等待画面稳定约 {1} 秒，另需加载和定位。UHD 或加密盘首帧可能需要几十秒。", frames, settleSeconds);
}

