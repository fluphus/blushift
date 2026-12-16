/** 展示层格式化工具（与后端契约解耦，纯函数）。 */

import { labels, tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import type { DetectionSource, DiscKind, DriveLeaseKind, PlayerEvent, ProbeState } from "./types";

export function normalizeLeaseKind(kind: DriveLeaseKind) {
  return kind === "cd_rip" ? "cdRip" : kind === "bd_rip" ? "bdRip" : kind;
}

const LEASE_LABELS: Record<ReturnType<typeof normalizeLeaseKind>, string> = labels({
  playback: "播放",
  cdRip: "CD 抓轨",
  bdRip: "蓝光抓取",
  backup: "整盘备份",
  probe: "探测",
});

export function leaseKindLabel(kind: DriveLeaseKind): string {
  const id = normalizeLeaseKind(kind);
  return Object.prototype.hasOwnProperty.call(LEASE_LABELS, id) ? LEASE_LABELS[id] : tr("使用中");
}

export const PROBE_STATE_LABELS: Record<ProbeState, string> = labels({
  ok: "正常",
  missing: "缺失",
  outdated: "版本过旧",
  warn: "警告",
});

export const DISC_KIND_LABELS: Record<DiscKind, string> = labels({
  data: "数据光盘",
  audioCd: "Audio CD",
  dvd: "DVD",
  bluRay: "Blu-ray",
  uhdBluRay: "UHD Blu-ray",
  blankMedia: "空白可写介质",
  unknown: "未识别",
});

/** 光盘类型对应的徽标色（复用 .badge 的变体）。 */
export const DISC_KIND_BADGES: Record<DiscKind, string> = {
  data: "neutral",
  audioCd: "warn",
  dvd: "ok",
  bluRay: "ok",
  uhdBluRay: "ok",
  blankMedia: "warn",
  unknown: "error",
};

export const DETECTION_LABELS: Record<DetectionSource, string> = labels({
  spti: "SPTI 直通",
  volumeFallback: "文件系统回退",
  unknown: "未知",
});

/* ─── 跨平台光驱标识（唯一归一化实现）────────────────────────────────────── */

/**
 * 归一化光驱标识为跨平台 canonical ID：
 * - **Windows**：`A`–`Z`（接受 `g` / `G:` / `G:\` / `G:/`）→ 单大写字母（`"G"`）；
 * - **Linux**：`sr0`–`sr35`（接受 `SR0` / `/dev/sr0`）→ 小写 `srN`（`"sr0"`）；
 * - 其它（多字符、越界编号、`sr00` 等前导零、路径、空串、`null`）→ `null`（不猜测）。
 *
 * 纯函数、零运行时依赖：`app/src/lib/*.test.ts` 可直接用 `node` 跑。
 */
export function normalizeDriveId(drive: string | null | undefined): string | null {
  if (drive === null || drive === undefined) return null;
  const trimmed = drive.trim();
  if (/^[A-Za-z](?::(?:[\\/])?)?$/.test(trimmed)) {
    return trimmed[0].toUpperCase();
  }
  const linux = /^(?:\/dev\/)?sr(\d+)$/i.exec(trimmed);
  if (linux !== null) {
    const digits = linux[1];
    const index = Number(digits);
    // 严格拒绝 `sr00`/`sr01` 等前导零写法：canonical 形式必须与 Number 输出一致。
    if (index >= 0 && index <= 35 && String(index) === digits) {
      return `sr${index}`;
    }
  }
  return null;
}

/** 是否是可识别的 Windows 盘符或 Linux 光驱标识。 */
export function isValidDriveId(drive: string | null | undefined): boolean {
  return normalizeDriveId(drive) !== null;
}

/**
 * 光驱 UI 徽标：Windows `"G"` → `"G:"`；Linux `"sr0"` → `"/dev/sr0"`。
 *
 * 非法值原样（trim 后）返回，避免界面凭空补造/吞掉用户输入；空值返回空串。
 */
export function formatDriveBadge(drive: string | null | undefined): string {
  const normalized = normalizeDriveId(drive);
  if (normalized === null) return (drive ?? "").trim();
  return normalized.startsWith("sr") ? `/dev/${normalized}` : `${normalized}:`;
}

/**
 * 从后端错误字符串（统一 `[CODE] 中文说明`）提取稳定错误码。
 *
 * 唯一实现（审查 Nit：ipc.ts / deps.ts / DriveModeCard 曾各自重复同一正则）；
 * 各业务模块只负责把读到的 code 映射成自己的提示文案。
 */
export function parseErrorCode(message: string): string | null {
  const match = /^\[([A-Z_]+)\]/.exec(message);
  return match?.[1] ?? null;
}

export function formatTime(date: Date): string {
  return date.toLocaleTimeString(uiLanguage(), {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
}

/** 容量格式化；null → “未知”。 */
export function formatBytes(bytes: number | null): string {
  if (bytes === null || !Number.isFinite(bytes) || bytes < 0) return tr("未知");
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 100 ? 0 : 1)} ${units[unit]}`;
}

/** 十六进制格式化（如 0x01FE）；后端原始字节/模式下使用。 */
export function formatHex(value: number, digits: number): string {
  const safe = Number.isFinite(value) ? Math.max(0, Math.trunc(value)) : 0;
  return `0x${safe.toString(16).toUpperCase().padStart(digits, "0")}`;
}

/* ─── player://event 展示 ─────────────────────────────────────────────── */

export function playerEventKindLabel(event: PlayerEvent): string {
  switch (event.kind) {
    case "startFile":
      return tr("加载开始");
    case "fileLoaded":
      return tr("加载完成");
    case "endFile":
      return tr("播放结束");
    case "discMenuActive":
      return tr("菜单状态");
    case "exit":
      return tr("进程退出");
    case "shutdown":
      return tr("mpv 关闭");
    case "disconnected":
      return tr("IPC 断开");
  }
}

export function describePlayerEvent(event: PlayerEvent): string {
  switch (event.kind) {
    case "startFile":
      return tr("开始加载媒体{0} · pid {1}", event.playlistEntryId !== null ? tr("（条目 #{0}）", event.playlistEntryId) : "", event.pid);
    case "fileLoaded":
      return tr("媒体加载完成{0} · pid {1}", event.playlistEntryId !== null ? tr("（条目 #{0}）", event.playlistEntryId) : "", event.pid);
    case "endFile":
      return tr("播放结束：{0}{1}{2} · {3}{4}", event.reason, event.fileError !== null ? ` · ${event.fileError}` : "", event.playlistEntryId !== null ? tr("（条目 #{0}）", event.playlistEntryId) : "", event.pid === 0 ? tr("pid 未知") : `pid ${event.pid}`, event.local === true ? tr("（用户主动停止）") : "");
    case "discMenuActive":
      return event.active === null
        ? tr("当前源不可用（未进入菜单）")
        : event.active
          ? tr("已进入光盘菜单")
          : tr("未进入光盘菜单");
    case "exit":
      return tr("mpv 已退出{0} · pid {1}", event.code !== null ? tr("（退出码 {0}）", event.code) : tr("（退出码未知）"), event.pid);
    case "shutdown":
      return tr("收到 mpv shutdown 事件 · pid {0}", event.pid);
    case "disconnected":
      return tr("mpv IPC 连接断开 · pid {0}", event.pid);
  }
}
