/**
 * 任务事件单订阅总线（审计 D7：消除同一事件的多份 `listen`）。
 *
 * 背景：`GlobalTaskMonitor` 与 `DiscRipPanel`/`CdPanel` 等页面各自 `listen()` 同一
 * `bdrip`/`cd`/`makemkv-backup`/`discprobe` 事件 → 同一 payload 被 N 个 Tauri 监听
 * 接收、N 次运行时校验、N 份状态写入。
 *
 * 方案：每个事件通道**只建立 1 个** Tauri `listen`，用引用计数管理生命周期：
 * - 第一个订阅者到达时建立监听；最后一个订阅者退订时注销；
 * - payload 运行时校验在本文件内完成**一次**，订阅者只会收到已验证事件；
 * - listen 建立失败经各订阅者的 `onListenError` 上报（保留各 hook 的 `listenError` 语义）；
 * - 非 Tauri 环境（浏览器预览/SSR）整体 no-op（与旧 hook 的 `__TAURI_INTERNALS__` 守卫一致）；
 * - StrictMode 双挂载安全：`listen` Promise 未落定期间订阅者全部退出时，落定后立即注销，
 *   期间新订阅者复用同一次 `listen`，不会重复建立；
 * - 事件是瞬时流而非可快照状态，因此不提供 `useSyncExternalStore`：各 hook 仍自行保存
 *   `event` state / `onEvent` / `expectedJobId` 过滤 / `reset`，行为不变。
 */

import { listen } from "@tauri-apps/api/event";
import { BD_PHASE_LABELS } from "./bdrip";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  BDRIP_EVENT,
  CD_EVENT,
  DISCPROBE_EVENT,
  MAKEMKV_BACKUP_EVENT,
  toErrorMessage,
} from "./ipc";
import type {
  BdRipEventDto,
  CdPhase,
  CdProgressEventDto,
  DiscProbeEventDto,
  DiscProbePhase,
  MakemkvBackupEventDto,
  MakemkvBackupPhase,
} from "./types";

/** 订阅回调（payload 已由总线校验，只会收到合法事件）。 */
export type TaskEventListener<T> = (event: T) => void;

/** 监听建立失败回调（每个订阅者各自持有，对应 hook 的 `listenError` state）。 */
export type TaskListenErrorHandler = (message: string) => void;

/** 退订函数。 */
export type TaskEventUnsubscribe = () => void;

/* ─── 运行时校验（原分散在 4 个 hook 内，现每通道只解析一次）──────────────── */

// 与协议中完整的阶段表共用一份清单，包含抓取结束后、终态前的 hashing。
const BD_RIP_PHASES = new Set(Object.keys(BD_PHASE_LABELS));

/** 运行时校验 payload（事件来自后端，但仍做防御：坏 payload 不进入状态）。 */
function isBdRipEvent(value: unknown): value is BdRipEventDto {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.jobId === "string" &&
    // R125：drive 为并行任务路由字段（ISO/目录来源为 null；老后端缺失按 null 处理）。
    (candidate.drive === undefined ||
      candidate.drive === null ||
      typeof candidate.drive === "string") &&
    typeof candidate.phase === "string" &&
    BD_RIP_PHASES.has(candidate.phase) &&
    typeof candidate.percent === "number" &&
    Number.isFinite(candidate.percent) &&
    (candidate.titleId === null || typeof candidate.titleId === "number") &&
    (candidate.titleIndex === null ||
      (typeof candidate.titleIndex === "number" && Number.isFinite(candidate.titleIndex))) &&
    (candidate.titleCount === null ||
      (typeof candidate.titleCount === "number" && Number.isFinite(candidate.titleCount))) &&
    (candidate.titlePercent === null ||
      (typeof candidate.titlePercent === "number" && Number.isFinite(candidate.titlePercent))) &&
    typeof candidate.message === "string" &&
    typeof candidate.hkStalled === "boolean" &&
    // R64：通用停滞字段（HK 或非 HK 的「无任何新输出」停滞）。
    typeof candidate.stalled === "boolean" &&
    (candidate.stallKind === null ||
      candidate.stallKind === "hk" ||
      candidate.stallKind === "generic") &&
    (candidate.stalledSeconds === null ||
      (typeof candidate.stalledSeconds === "number" &&
        Number.isFinite(candidate.stalledSeconds))) &&
    // R95：自动重试轮次/错误分类（老后端可能缺省；缺省视为 0/null/false）。
    (candidate.round === undefined ||
      (typeof candidate.round === "number" && Number.isFinite(candidate.round))) &&
    (candidate.maxRounds === undefined ||
      (typeof candidate.maxRounds === "number" && Number.isFinite(candidate.maxRounds))) &&
    (candidate.errorKind === undefined ||
      candidate.errorKind === null ||
      typeof candidate.errorKind === "string") &&
    (candidate.retryable === undefined || typeof candidate.retryable === "boolean") &&
    typeof candidate.at === "string"
  );
}

const CD_PHASES: ReadonlySet<CdPhase> = new Set<CdPhase>([
  "probing",
  "reading",
  "htoa",
  "encoding",
  "verifying",
  "writing",
  "done",
  "error",
  "cancelled",
]);

/** 运行时校验 payload（事件来自后端，但仍做防御：坏 payload 不进入状态）。 */
function isCdProgressEvent(value: unknown): value is CdProgressEventDto {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.jobId === "string" &&
    // R125：drive 为并行任务路由必需字段；老后端缺失时视为未知盘（仍接受事件）。
    (candidate.drive === undefined || typeof candidate.drive === "string") &&
    typeof candidate.phase === "string" &&
    CD_PHASES.has(candidate.phase as CdPhase) &&
    typeof candidate.percent === "number" &&
    // R60 Minor 11：`typeof NaN === "number"`，必须排掉非有限数（进度条/百分比会渲染成 NaN%）。
    Number.isFinite(candidate.percent) &&
    (candidate.track === null ||
      (typeof candidate.track === "number" && Number.isFinite(candidate.track))) &&
    // R133：读盘帧进度（老后端缺省 → 视为 null；非法值直接丢弃事件）。
    (candidate.framesRead === undefined ||
      candidate.framesRead === null ||
      (typeof candidate.framesRead === "number" &&
        Number.isFinite(candidate.framesRead) &&
        candidate.framesRead >= 0)) &&
    (candidate.framesTotal === undefined ||
      candidate.framesTotal === null ||
      (typeof candidate.framesTotal === "number" &&
        Number.isFinite(candidate.framesTotal) &&
        candidate.framesTotal >= 0)) &&
    // R95：读盘重试元信息（老后端可能缺省；缺省视为 null/false，不丢事件）。
    (candidate.attempt === undefined ||
      candidate.attempt === null ||
      (typeof candidate.attempt === "number" && Number.isFinite(candidate.attempt))) &&
    (candidate.maxAttempts === undefined ||
      candidate.maxAttempts === null ||
      (typeof candidate.maxAttempts === "number" &&
        Number.isFinite(candidate.maxAttempts))) &&
    (candidate.round === undefined ||
      candidate.round === null ||
      (typeof candidate.round === "number" && Number.isFinite(candidate.round))) &&
    (candidate.errorKind === undefined ||
      candidate.errorKind === null ||
      typeof candidate.errorKind === "string") &&
    (candidate.retryable === undefined || typeof candidate.retryable === "boolean") &&
    typeof candidate.message === "string" &&
    typeof candidate.at === "string"
  );
}

const MAKEMKV_BACKUP_PHASES: ReadonlySet<MakemkvBackupPhase> = new Set<MakemkvBackupPhase>([
  "starting",
  "backup",
  "hk",
  "warning",
  "done",
  "failed",
  "cancelled",
]);

/** 运行时校验 payload（事件来自后端，但仍做防御：坏 payload 不进入状态）。 */
function isMakemkvBackupEvent(value: unknown): value is MakemkvBackupEventDto {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.jobId === "string" &&
    typeof candidate.phase === "string" &&
    MAKEMKV_BACKUP_PHASES.has(candidate.phase as MakemkvBackupPhase) &&
    typeof candidate.percent === "number" &&
    Number.isFinite(candidate.percent) &&
    (candidate.bytes === null ||
      (typeof candidate.bytes === "number" && Number.isFinite(candidate.bytes))) &&
    typeof candidate.message === "string" &&
    typeof candidate.done === "boolean" &&
    typeof candidate.failed === "boolean" &&
    (candidate.errorCode === null || typeof candidate.errorCode === "string") &&
    (candidate.errorMessage === null || typeof candidate.errorMessage === "string") &&
    typeof candidate.hkStalled === "boolean" &&
    typeof candidate.stalled === "boolean" &&
    (candidate.stallKind === null ||
      candidate.stallKind === "hk" ||
      candidate.stallKind === "generic") &&
    (candidate.stalledSeconds === null ||
      (typeof candidate.stalledSeconds === "number" &&
        Number.isFinite(candidate.stalledSeconds))) &&
    typeof candidate.at === "string"
  );
}

const DISC_PROBE_PHASES: ReadonlySet<DiscProbePhase> = new Set<DiscProbePhase>([
  "starting",
  "driveScan",
  "probing",
  "hk",
  // R117：通用静默判定/同槽位自动静默重试阶段。
  "stallDetected",
  "retrying",
  "done",
  "error",
  "cancelled",
]);

/** 运行时校验 payload（事件来自后端，坏 payload 不进入状态）。 */
function isDiscProbeEvent(value: unknown): value is DiscProbeEventDto {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.probeId === "string" &&
    typeof candidate.phase === "string" &&
    DISC_PROBE_PHASES.has(candidate.phase as DiscProbePhase) &&
    typeof candidate.elapsedMs === "number" &&
    Number.isFinite(candidate.elapsedMs) &&
    typeof candidate.message === "string" &&
    (candidate.drive === null || typeof candidate.drive === "string") &&
    (candidate.hk === null || (typeof candidate.hk === "object" && candidate.hk !== null)) &&
    typeof candidate.at === "string"
  );
}

/* ─── 单监听通道基础设施 ────────────────────────────────────────────────── */

/** 是否处于 Tauri WebView（浏览器预览/SSR 下总线整体 no-op）。 */
function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

interface TaskEventSubscription<T> {
  readonly onEvent: TaskEventListener<T>;
  readonly onError: TaskListenErrorHandler | undefined;
}

interface TaskEventChannel<T> {
  readonly eventName: string;
  readonly isEvent: (payload: unknown) => payload is T;
  readonly subscriptions: Set<TaskEventSubscription<T>>;
  /** 已建立的唯一 Tauri 监听（null = 尚未建立）。 */
  unlisten: UnlistenFn | null;
  /** `listen()` 进行中的 Promise（并发订阅复用同一次调用，避免重复监听）。 */
  starting: Promise<void> | null;
}

function createTaskEventChannel<T>(
  eventName: string,
  isEvent: (payload: unknown) => payload is T,
): TaskEventChannel<T> {
  return {
    eventName,
    isEvent,
    subscriptions: new Set<TaskEventSubscription<T>>(),
    unlisten: null,
    starting: null,
  };
}

/** 向当前订阅者上报监听建立失败（不缓存：后续订阅会重试 `listen`）。 */
function reportListenError<T>(channel: TaskEventChannel<T>, message: string): void {
  // 快照遍历：回调内退订不影响本轮其余订阅者。
  for (const subscription of [...channel.subscriptions]) {
    if (!channel.subscriptions.has(subscription)) continue;
    subscription.onError?.(message);
  }
}

/** 已校验 payload 只解析一次，再分发给当前订阅者。 */
function dispatchEvent<T>(channel: TaskEventChannel<T>, payload: unknown): void {
  if (!channel.isEvent(payload)) return;
  for (const subscription of [...channel.subscriptions]) {
    if (!channel.subscriptions.has(subscription)) continue;
    subscription.onEvent(payload);
  }
}

/** 建立本通道唯一监听（幂等；进行中的 `listen` 不会重复调用）。 */
function startListening<T>(channel: TaskEventChannel<T>): void {
  if (!isTauriRuntime()) return;
  if (channel.unlisten !== null || channel.starting !== null) return;

  let pending: Promise<UnlistenFn>;
  try {
    pending = listen<unknown>(channel.eventName, (incoming) => {
      dispatchEvent(channel, incoming.payload);
    });
  } catch (error: unknown) {
    // `listen` 极少同步抛错；按监听失败处理，保持 hook 的 listenError 语义。
    reportListenError(channel, toErrorMessage(error));
    return;
  }

  // 用 then(onFulfilled, onRejected) 而非 then().catch()：注销失败不应被当成监听失败。
  channel.starting = pending.then(
    (unlisten) => {
      channel.starting = null;
      if (channel.subscriptions.size === 0) {
        // 竞态：listen 建立期间订阅者已全部退出（StrictMode 卸载/路由切走）→ 立即注销防泄漏。
        stopListening(unlisten);
        return;
      }
      channel.unlisten = unlisten;
    },
    (error: unknown) => {
      channel.starting = null;
      // 失败后允许重试：新订阅者会再次 `listen`，并各自收到可展示错误。
      reportListenError(channel, toErrorMessage(error));
    },
  );
}

/** 注销已建立的监听（清理路径吞掉注销错误，避免破坏 React 卸载流程）。 */
function stopListening(unlisten: UnlistenFn | null): void {
  if (unlisten === null) return;
  try {
    unlisten();
  } catch {
    // Tauri 监听已失效（窗口关闭等）：无需上报，退订语义已完成。
  }
}

/** 订阅一个通道；返回退订函数（非 Tauri 环境直接 no-op）。 */
function subscribeTaskEvent<T>(
  channel: TaskEventChannel<T>,
  listener: TaskEventListener<T>,
  onListenError?: TaskListenErrorHandler,
): TaskEventUnsubscribe {
  if (!isTauriRuntime()) return () => undefined;

  const subscription: TaskEventSubscription<T> = { onEvent: listener, onError: onListenError };
  channel.subscriptions.add(subscription);
  startListening(channel);

  return () => {
    // 幂等：重复调用退订不会误伤后续订阅（同一个 unsubscribe 只会生效一次）。
    if (!channel.subscriptions.delete(subscription)) return;
    if (channel.subscriptions.size > 0) return;
    // 最后一个订阅者退出：监听已建立则立即注销；仍在 starting 则由其落定分支注销。
    const unlisten = channel.unlisten;
    channel.unlisten = null;
    stopListening(unlisten);
  };
}

/* ─── 四个任务事件通道（每通道全局唯一监听）───────────────────────────────── */

const bdRipChannel = createTaskEventChannel(BDRIP_EVENT, isBdRipEvent);
const cdChannel = createTaskEventChannel(CD_EVENT, isCdProgressEvent);
const makemkvBackupChannel = createTaskEventChannel(MAKEMKV_BACKUP_EVENT, isMakemkvBackupEvent);
const discProbeChannel = createTaskEventChannel(DISCPROBE_EVENT, isDiscProbeEvent);

/** 订阅 `bdrip://event`（BD/DVD 抓取进度）；多订阅者共享唯一 Tauri 监听。 */
export function subscribeBdRipProgress(
  listener: TaskEventListener<BdRipEventDto>,
  onListenError?: TaskListenErrorHandler,
): TaskEventUnsubscribe {
  return subscribeTaskEvent(bdRipChannel, listener, onListenError);
}

/** 订阅 `cd://event`（CD 抓轨进度）；多订阅者共享唯一 Tauri 监听。 */
export function subscribeCdProgress(
  listener: TaskEventListener<CdProgressEventDto>,
  onListenError?: TaskListenErrorHandler,
): TaskEventUnsubscribe {
  return subscribeTaskEvent(cdChannel, listener, onListenError);
}

/** 订阅 `makemkvbackup://event`（整盘备份进度）；多订阅者共享唯一 Tauri 监听。 */
export function subscribeMakemkvBackupProgress(
  listener: TaskEventListener<MakemkvBackupEventDto>,
  onListenError?: TaskListenErrorHandler,
): TaskEventUnsubscribe {
  return subscribeTaskEvent(makemkvBackupChannel, listener, onListenError);
}

/** 订阅 `discprobe://event`（标题探测进度）；多订阅者共享唯一 Tauri 监听。 */
export function subscribeDiscProbeProgress(
  listener: TaskEventListener<DiscProbeEventDto>,
  onListenError?: TaskListenErrorHandler,
): TaskEventUnsubscribe {
  return subscribeTaskEvent(discProbeChannel, listener, onListenError);
}
