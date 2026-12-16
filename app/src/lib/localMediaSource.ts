/**
 * 播放 / 抓取两套「本地媒体来源」输入共享的单一状态。
 *
 * 背景：光盘页（OpticalHub）的「本地镜像 / 视频」输入（播放用）与抓取工作区
 * （DiscRipPanel）的「来源值」输入原本各自用 `useState`，两处填同一份路径要重复输入，
 * 切到 LOCAL 槽位时抓取侧还会把来源清空。本模块把两者合并为一个模块级 store：
 *
 * - **单一事实来源**：`{ kind, value, updatedAt }`；两处输入都从这里读写，切槽位/切页不丢；
 * - **持久化**：写入 `localStorage`（隐私模式/不可用时退化为仅内存共享，不抛错）；
 * - **订阅**：`useSyncExternalStore` + 模块级订阅者，同窗口两组件即时同步；
 *   另监听 `storage` 事件，多窗口/刷新后也能读到同一值；
 * - **不伪造数据**：读取持久化记录时校验 `kind` 与 `value`；非法/缺失 → 返回空来源，
 *   **不猜测**（不会凭路径内容反推 ISO/BDMV，也不会自动开始播放或抓取）；
 * - **不改变命令语义**：本模块只持有输入值，探测/抓取/播放仍由页面在用户动作后发起。
 *
 * 种类映射（两侧命名不同，显式转换、不靠猜）：
 * - `OpticalHub`：本地播放输入没有种类概念，按用户动作/扩展名推断
 *   （`.iso` → `iso`；视频文件 → `file`；目录/其它 → `bdmv`，见 `inferLocalSourceKind`）；
 * - `DiscRipPanel`：`BdSourceKind = "disc" | "iso" | "file" | "dev"`，其中 `file` 指
 *   BDMV / VIDEO_TS 目录 → 共享 store 的 `bdmv`；
 * - `disc`（物理光驱盘符/租约）**不写入**共享 store：盘符由 OpticalHub 的槽位与
 *   `DiscRipPanel.externalSource` 驱动，写进来会覆盖本地路径；`disc` 仍保留在合法
 *   kind 集合中用于兼容已有持久化记录（读取时按 disc 格式校验，不猜）；
 * - `dev` 设备名两侧同名，可共享显示（抓取侧仍按原逻辑做设备名/租约校验）。
 */

import { useSyncExternalStore } from "react";
import { validateSourceValue } from "./makemkv-cli";
import type { BdSourceKind } from "./types";

/** 共享来源种类。`disc` 仅用于兼容/校验持久化记录，两处 UI 都不会主动写入。 */
export type LocalSourceKind = "disc" | "iso" | "bdmv" | "file" | "dev";

/** 共享本地来源快照（不可变；每次写入生成新对象供 `useSyncExternalStore` 比较）。 */
export interface LocalMediaSource {
  /** `null` = 尚未设置/持久化记录不可信（不猜测，不自动填充）。 */
  kind: LocalSourceKind | null;
  /** 来源值（保留用户输入原样，不 trim，避免输入过程中的尾随空格被吃掉）。 */
  value: string;
  /** 最近一次写入时间（epoch ms；读取旧记录时可为 0）。 */
  updatedAt: number;
}

/** localStorage 键（新键；旧键不存在时按空来源处理，不读取其它键猜测）。 */
export const LOCAL_SOURCE_STORAGE_KEY = "bluray-suite.local-media-source.v1";

export const LOCAL_SOURCE_KINDS: readonly LocalSourceKind[] = Object.freeze([
  "disc",
  "iso",
  "bdmv",
  "file",
  "dev",
]);

const EMPTY_LOCAL_SOURCE: LocalMediaSource = Object.freeze({
  kind: null,
  value: "",
  updatedAt: 0,
});

/** 抓取侧种类 → 共享 store 种类（抓取侧 `file` 是 BDMV/VIDEO_TS 目录）。 */
const DISC_RIP_KIND_TO_LOCAL_KIND: Record<BdSourceKind, LocalSourceKind> = {
  disc: "disc",
  iso: "iso",
  file: "bdmv",
  dev: "dev",
};

/** 共享 store 种类 → 抓取侧种类（`bdmv`/`file` 共用抓取侧唯一的路径来源 `file`）。 */
const LOCAL_KIND_TO_DISC_RIP_KIND: Record<Exclude<LocalSourceKind, "disc">, BdSourceKind> =
  {
    iso: "iso",
    bdmv: "file",
    file: "file",
    dev: "dev",
  };

/** 已知种类判定（读取持久化记录时使用；未知字符串一律视为非法）。 */
export function isLocalSourceKind(value: unknown): value is LocalSourceKind {
  return (
    typeof value === "string" &&
    (LOCAL_SOURCE_KINDS as readonly string[]).includes(value)
  );
}

/** 抓取侧来源种类 → 共享 store 种类（`file` → `bdmv`；`disc` → `disc`，仅兼容）。 */
export function discRipKindToLocalKind(kind: BdSourceKind): LocalSourceKind {
  return DISC_RIP_KIND_TO_LOCAL_KIND[kind];
}

/**
 * 共享 store 种类 → 抓取侧来源种类。
 *
 * `bdmv` 与 `file` 都落到抓取侧 `file`（抓取侧只有 BDMV/VIDEO_TS 目录这一种路径来源）；
 * `disc` / `null` 返回 `null`：物理盘符与租约由 OpticalHub 槽位驱动，不从共享输入推断。
 */
export function localKindToDiscRipKind(
  kind: LocalSourceKind | null,
): BdSourceKind | null {
  if (kind === null || kind === "disc") return null;
  return LOCAL_KIND_TO_DISC_RIP_KIND[kind];
}

/** 路径类来源（绝对路径语义；彼此之间可以沿用同一输入值）。 */
export function isPathLocalKind(
  kind: LocalSourceKind | null,
): kind is "iso" | "bdmv" | "file" {
  return kind === "iso" || kind === "bdmv" || kind === "file";
}

/**
 * 抓取侧切换来源种类时，是否可沿用共享输入值。
 *
 * 路径类来源（iso/bdmv/file）互用同一路径；`dev` 只与 `dev` 互用（设备名不是路径）；
 * `disc` 不参与共享（来源值由光驱选择决定）。沿用后仍会走原有 `validateSourceValue`
 * 校验，不合法时探测/抓取会按原逻辑报错。
 */
export function canReuseLocalValue(
  next: BdSourceKind,
  previous: LocalSourceKind | null,
): boolean {
  if (next === "disc") return false;
  if (next === "dev") return previous === "dev";
  return isPathLocalKind(previous);
}

/** 视频/镜像扩展名（用于 OpticalHub 本地输入的种类推断；只认明确后缀，不猜内容）。 */
const VIDEO_FILE_EXTENSION = /\.(?:mkv|m2ts|mts|mp4|m4v|mov|avi|wmv|mpg|mpeg|ts)$/i;

/**
 * 根据 OpticalHub 本地输入的路径推断共享种类：
 * `.iso` → `iso`；视频文件 → `file`；其余（目录/未知后缀）沿用上次的路径类种类，
 * 没有可沿用的种类时按 OpticalHub 的主用途（BDMV 原盘目录）记为 `bdmv`。
 *
 * 仅用于给「抓取侧」提供种类提示，播放命令始终由后端 `player_plan_local_media`
 * 按真实路径探测，不依赖这里推断的结果。
 */
export function inferLocalSourceKind(
  value: string,
  previous: LocalSourceKind | null,
): LocalSourceKind {
  const trimmed = value.trim();
  if (/\.iso$/i.test(trimmed)) return "iso";
  if (VIDEO_FILE_EXTENSION.test(trimmed)) return "file";
  if (isPathLocalKind(previous)) return previous;
  return "bdmv";
}

function safeParseJson(raw: string): unknown {
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return undefined;
  }
}

/**
 * 校验持久化记录：`kind` 必须是已知种类、`value` 必须是非空字符串，并通过既有
 * `validateSourceValue`（ISO/BDMV 绝对路径、dev 不含空白、disc 盘符/index）。
 * 任一项不合法 → 空来源（**不猜测、不自动填充**）。
 */
function sanitizePersistedSource(input: unknown): LocalMediaSource {
  if (typeof input !== "object" || input === null) return EMPTY_LOCAL_SOURCE;
  const record = input as Record<string, unknown>;
  const kind = record.kind;
  const value = record.value;
  if (!isLocalSourceKind(kind) || typeof value !== "string") return EMPTY_LOCAL_SOURCE;
  if (value.trim() === "") return EMPTY_LOCAL_SOURCE;
  const checked = validateSourceValue(
    localKindToDiscRipKind(kind) ?? "disc",
    value,
  );
  if (!checked.ok) return EMPTY_LOCAL_SOURCE;
  const updatedAt =
    typeof record.updatedAt === "number" && Number.isFinite(record.updatedAt)
      ? record.updatedAt
      : 0;
  return { kind, value, updatedAt };
}

function readPersistedSource(): LocalMediaSource {
  if (typeof window === "undefined") return EMPTY_LOCAL_SOURCE;
  try {
    const raw = window.localStorage.getItem(LOCAL_SOURCE_STORAGE_KEY);
    if (raw === null) return EMPTY_LOCAL_SOURCE;
    return sanitizePersistedSource(safeParseJson(raw));
  } catch {
    // localStorage 不可用（隐私模式/配额）：退化为仅内存共享，不影响功能。
    return EMPTY_LOCAL_SOURCE;
  }
}

let currentSource: LocalMediaSource = readPersistedSource();
const subscribers = new Set<() => void>();

function sameSource(left: LocalMediaSource, right: LocalMediaSource): boolean {
  return left.kind === right.kind && left.value === right.value;
}

function notify(next: LocalMediaSource): void {
  currentSource = next;
  for (const listener of subscribers) listener();
}

/** 当前共享来源快照（`useSyncExternalStore` 的 getSnapshot；引用稳定）。 */
export function getLocalMediaSource(): LocalMediaSource {
  return currentSource;
}

/** 订阅共享来源变化；返回退订函数。 */
export function subscribeLocalMediaSource(listener: () => void): () => void {
  subscribers.add(listener);
  return () => {
    subscribers.delete(listener);
  };
}

/**
 * 写入共享来源（两处输入的唯一写入口）。
 *
 * - 同 kind+value 重复写入不通知（避免输入/同步互相触发）；
 * - localStorage 写入失败不影响内存共享；
 * - **不触发**任何播放/探测/抓取：调用方仍负责各自的预览清理与 busy/租约守卫。
 */
export function setLocalMediaSource(kind: LocalSourceKind, value: string): void {
  if (currentSource.kind === kind && currentSource.value === value) return;
  const next: LocalMediaSource = { kind, value, updatedAt: Date.now() };
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(
        LOCAL_SOURCE_STORAGE_KEY,
        JSON.stringify(next),
      );
    } catch {
      // 同上：持久化失败只影响重启后记忆，不影响本次共享。
    }
  }
  notify(next);
}

/**
 * 多窗口/刷新同步：另一个窗口写入时本窗口 store 跟随；非法/缺失值同样按空来源处理。
 * 模块级只注册一次监听（应用生命周期内常驻，无副作用）。
 */
function handleStorageEvent(event: StorageEvent): void {
  if (event.key !== LOCAL_SOURCE_STORAGE_KEY) return;
  const next =
    event.newValue === null
      ? EMPTY_LOCAL_SOURCE
      : sanitizePersistedSource(safeParseJson(event.newValue));
  if (sameSource(next, currentSource)) return;
  notify(next);
}

if (typeof window !== "undefined") {
  window.addEventListener("storage", handleStorageEvent);
}

/**
 * React 绑定：两处输入分别调用本 hook 读同一份状态；写入用 `setLocalMediaSource`。
 *
 * 服务端/非浏览器渲染时 getServerSnapshot 返回初始快照（本应用无 SSR，仅为类型完整）。
 */
export function useLocalMediaSource(): LocalMediaSource {
  return useSyncExternalStore(
    subscribeLocalMediaSource,
    getLocalMediaSource,
    getLocalMediaSource,
  );
}
