import { tr } from "../i18n/text.ts";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { copyText } from "../lib/clipboard";
import { toErrorMessage } from "../lib/ipc";

/**
 * 全局通知（工作区底部）：命令错误统一入口。
 *
 * - `pushError(title, error, hint?, source?)`：错误统一入口，来源缺省 `system`（常驻）；
 * - `push(...)`：用户反馈默认自动关闭。任务和系统告警常驻，普通系统提示可指定关闭时间。
 * - **通知历史**：所有 toast 同时归档为 {@link ToastNotification}（最新在前，最多 100 条），
 *   写入 localStorage 并在刷新后恢复；error/warn 默认未读，info/success 直接视为已读；
 * - **来源分类**（{@link ToastSource}）：`user` = 人工点击/输入后直接返回的校验/完成/失败
 *   （含手动光驱读取/自检/刷新/取消请求，即使耗时数秒），可自动消失（info/success 6s，
 *   error/warn 8s）；`task` = 人工触发但结果异步返回的长任务（抓取/备份/播放/安装更新/
 *   CLI 命令/批量探测等）、`system` = 后台/自动事件（缺省），两者默认常驻；
 * - **未读**：`unreadCount` 只统计未读的 error/warn，供日志按钮徽标与「通知」tab 使用；
 *   `markAllNotificationsRead` 清未读但保留历史，`clearNotifications` 清空历史；
 * - 无障碍：error → `role="alert"`，其余 → `role="status"`，容器 `aria-label="通知"`。
 */

export type ToastKind = "error" | "warn" | "info" | "success";

/**
 * 通知来源（决定默认消失策略）：
 * - `user`：人工直接触发且结果立即返回（<1s 校验失败、命令立即失败、复制/保存成功等）；
 * - `task`：人工触发但结果异步/长任务（抓取、备份、探测、抓轨、依赖安装、元数据/播放等）；
 * - `system`：自动化/后台/系统事件；**缺省值**（无法确定来源的旧调用也按此常驻）。
 */
export type ToastSource = "user" | "task" | "system";

export interface ToastInput {
  kind?: ToastKind;
  /** 来源分类；省略 = `system`（常驻）。 */
  source?: ToastSource;
  title?: string;
  message: string;
  /** 展开的原始详情（错误原文/多行诊断），不截断、原样展示并可复制。 */
  detail?: string;
  /**
   * 可选自动关闭时长（ms）；null = 不自动关闭。
   * 仅用户反馈和普通系统提示可指定关闭时间。
   */
  autoDismissMs?: number | null;
}

interface ToastItem {
  id: number;
  kind: ToastKind;
  title: string | null;
  message: string;
  detail: string | null;
  autoDismissMs: number | null;
}

/** 归档的一条通知（toast 历史），持久化到 localStorage。 */
export interface ToastNotification {
  id: number;
  /** ISO 8601 时间戳（归档时刻）。 */
  ts: string;
  kind: ToastKind;
  source: ToastSource;
  title: string | null;
  message: string;
  detail: string | null;
  /** 是否已读：error/warn 默认未读，info/success 默认已读。 */
  read: boolean;
}

export interface ToastApi {
  push: (input: ToastInput) => number;
  /** `source` 省略 = `system`（常驻）；传 `user` 时 error/warn 8s 自动消失。 */
  pushError: (title: string, error: unknown, hint?: string, source?: ToastSource) => number;
  dismiss: (id: number) => void;
  /** 把所有通知标记为已读（保留历史）。 */
  markAllNotificationsRead: () => void;
  /** 清空通知历史（含未读）。 */
  clearNotifications: () => void;
}

interface NotificationHistory {
  notifications: ToastNotification[];
  unreadCount: number;
}

const ToastContext = createContext<ToastApi | null>(null);
const VisibleToasts = createContext<readonly ToastItem[]>([]);
const NotificationHistoryContext = createContext<NotificationHistory | null>(null);

const MAX_TOASTS = 5;
const DEFAULT_INFO_MS = 6000;
/** 人工即时触发（source=user）的 error/warn 默认自动关闭时长；归档与未读不受影响。 */
const DEFAULT_USER_ALERT_MS = 8000;

/**
 * user 来源的默认消失策略：
 * - info/success 6s（带 detail 保持不自动关，便于复制原文）；
 * - error/warn 8s。
 */
function defaultAutoDismissMs(
  kind: ToastKind,
  source: ToastSource,
  hasDetail: boolean,
): number | null {
  if (source !== "user") return null;
  if (kind === "info" || kind === "success") return hasDetail ? null : DEFAULT_INFO_MS;
  return DEFAULT_USER_ALERT_MS;
}

/** 通知历史上限（超出时淘汰最旧记录）。 */
const MAX_NOTIFICATIONS = 100;
/** localStorage 键（新键；损坏/非法记录按「空历史」或丢弃该条处理，不抛错）。 */
export const NOTIFICATIONS_STORAGE_KEY = "blushift.notifications.v1";
/**
 * 单条 message/detail 的持久化上限：错误原文可能包含超长栈，100 条 × 全量文本
 * 会顶满 localStorage 配额。超长部分只在历史中截断（当前 toast 仍展示原文）。
 */
const MAX_STORED_TEXT_LENGTH = 10_000;

function clampStoredText(value: string): string {
  return value.length > MAX_STORED_TEXT_LENGTH ? value.slice(0, MAX_STORED_TEXT_LENGTH) : value;
}

function isToastKind(value: unknown): value is ToastKind {
  return value === "error" || value === "warn" || value === "info" || value === "success";
}

function isToastSource(value: unknown): value is ToastSource {
  return value === "user" || value === "task" || value === "system";
}

function readStoredOptionalText(value: unknown): string | null {
  if (typeof value !== "string" || value === "") return null;
  return clampStoredText(value);
}

/**
 * 读取持久化通知历史：
 * - localStorage 不可用 / JSON 损坏 / 非数组 → 空历史（不抛错、不猜测）；
 * - 单条字段非法（id/ts/kind/message）→ 丢弃该条，其余保留；
 * - 去重 id、按最新在前截断到 {@link MAX_NOTIFICATIONS} 条。
 */
function loadNotificationHistory(): ToastNotification[] {
  if (typeof window === "undefined") return [];
  let raw: string | null = null;
  try {
    raw = window.localStorage.getItem(NOTIFICATIONS_STORAGE_KEY);
  } catch {
    return [];
  }
  if (raw === null) return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw) as unknown;
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const loaded: ToastNotification[] = [];
  const seenIds = new Set<number>();
  for (const row of parsed) {
    if (loaded.length >= MAX_NOTIFICATIONS) break;
    if (typeof row !== "object" || row === null) continue;
    const record = row as Record<string, unknown>;
    const id =
      typeof record.id === "number" && Number.isFinite(record.id) ? Math.trunc(record.id) : 0;
    const ts = typeof record.ts === "string" ? record.ts : "";
    if (
      id <= 0 ||
      seenIds.has(id) ||
      !isToastKind(record.kind) ||
      typeof record.message !== "string" ||
      ts === "" ||
      Number.isNaN(Date.parse(ts))
    ) {
      continue;
    }
    seenIds.add(id);
    loaded.push({
      id,
      ts,
      kind: record.kind,
      source: isToastSource(record.source) ? record.source : "system",
      title: readStoredOptionalText(record.title),
      message: clampStoredText(record.message),
      detail: readStoredOptionalText(record.detail),
      // 兼容缺少 read 的旧/残缺记录：error/warn 视为未读，其余视为已读。
      read:
        typeof record.read === "boolean"
          ? record.read
          : record.kind !== "error" && record.kind !== "warn",
    });
  }
  return loaded;
}

/** 写入通知历史；隐私模式/配额耗尽等失败只影响刷新后记忆，不影响界面。 */
function saveNotificationHistory(notifications: ToastNotification[]): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(
      NOTIFICATIONS_STORAGE_KEY,
      JSON.stringify(notifications.slice(0, MAX_NOTIFICATIONS)),
    );
  } catch {
    // 持久化失败忽略：本次会话内历史仍完整。
  }
}

export function useToast(): ToastApi {
  const api = useContext(ToastContext);
  if (api === null) throw new Error(tr("useToast 必须在 <ToastProvider> 内使用"));
  return api;
}

export function useNotificationHistory(): NotificationHistory {
  const history = useContext(NotificationHistoryContext);
  if (history === null) throw new Error(tr("useNotificationHistory 必须在 <ToastProvider> 内使用"));
  return history;
}

export function ToastProvider({ children }: { children: ReactNode }) {
  const [toasts, setToasts] = useState<ToastItem[]>([]);
  const nextIdRef = useRef(1);
  const timersRef = useRef(new Map<number, number>());
  // 通知历史：首次渲染读取 localStorage，并把 id 计数器抬到历史最大 id 之后（刷新后 id 不冲突）。
  const [notifications, setNotifications] = useState<ToastNotification[]>(() => {
    const loaded = loadNotificationHistory();
    const maxId = loaded.reduce((max, item) => Math.max(max, item.id), 0);
    nextIdRef.current = Math.max(nextIdRef.current, maxId + 1);
    return loaded;
  });

  const dismiss = useCallback((id: number) => {
    const timer = timersRef.current.get(id);
    if (timer !== undefined) {
      window.clearTimeout(timer);
      timersRef.current.delete(id);
    }
    setToasts((current) => current.filter((toast) => toast.id !== id));
  }, []);

  const push = useCallback(
    (input: ToastInput): number => {
      const kind = input.kind ?? "info";
      const source = input.source ?? "system";
      const id = nextIdRef.current++;
      const transient = source === "user" || (source === "system" && (kind === "info" || kind === "success"));
      const autoDismissMs = transient && input.autoDismissMs !== undefined
        ? input.autoDismissMs
        : defaultAutoDismissMs(kind, source, input.detail !== undefined);
      const item: ToastItem = {
        id,
        kind,
        title: input.title ?? null,
        message: input.message,
        detail: input.detail ?? null,
        autoDismissMs,
      };
      // 所有 toast 都归档进通知历史（与屏幕上的 5 条 toast 上限/自动关闭相互独立）；
      // error/warn 默认未读，info/success 默认已读。
      const notification: ToastNotification = {
        id,
        ts: new Date().toISOString(),
        kind,
        source,
        title: item.title === null ? null : clampStoredText(item.title),
        message: clampStoredText(item.message),
        detail: item.detail === null ? null : clampStoredText(item.detail),
        read: kind === "info" || kind === "success",
      };
      setNotifications((current) => [notification, ...current].slice(0, MAX_NOTIFICATIONS));
      // 只保留最近 MAX_TOASTS 条，防止错误风暴铺满屏幕；被淘汰项必须清掉定时器，
      // 否则已卸载 toast 的 dismiss 定时器会空跑（R29 Minor 2）。
      setToasts((current) => {
        const next = [...current, item];
        while (next.length > MAX_TOASTS) {
          const evicted = next.shift();
          if (evicted === undefined) break;
          const timer = timersRef.current.get(evicted.id);
          if (timer !== undefined) {
            window.clearTimeout(timer);
            timersRef.current.delete(evicted.id);
          }
        }
        return next;
      });
      if (autoDismissMs !== null) {
        const timer = window.setTimeout(() => dismiss(id), autoDismissMs);
        timersRef.current.set(id, timer);
      }
      return id;
    },
    [dismiss],
  );

  const pushError = useCallback(
    (title: string, error: unknown, hint?: string, source: ToastSource = "system"): number => {
      const raw = toErrorMessage(error);
      return push({
        kind: "error",
        source,
        title,
        message: hint ?? raw,
        detail: hint !== undefined ? raw : undefined,
      });
    },
    [push],
  );

  /** 清未读、保留历史；没有未读时不产生新数组（避免无意义重渲染/重复持久化）。 */
  const markAllNotificationsRead = useCallback(() => {
    setNotifications((current) =>
      current.some((notification) => !notification.read)
        ? current.map((notification) =>
            notification.read ? notification : { ...notification, read: true },
          )
        : current,
    );
  }, []);

  const clearNotifications = useCallback(() => {
    setNotifications((current) => (current.length === 0 ? current : []));
  }, []);

  /** 未读数只统计 error/warn 通知（与后端运行日志无关）。 */
  const unreadCount = useMemo(
    () =>
      notifications.reduce(
        (count, notification) =>
          !notification.read &&
          (notification.kind === "error" || notification.kind === "warn")
            ? count + 1
            : count,
        0,
      ),
    [notifications],
  );

  const api = useMemo<ToastApi>(
    () => ({ push, pushError, dismiss, markAllNotificationsRead, clearNotifications }),
    [push, pushError, dismiss, markAllNotificationsRead, clearNotifications],
  );
  const history = useMemo(
    () => ({ notifications, unreadCount }),
    [notifications, unreadCount],
  );

  useEffect(() => {
    saveNotificationHistory(notifications);
  }, [notifications]);

  useEffect(() => {
    const timers = timersRef.current;
    return () => {
      for (const timer of timers.values()) window.clearTimeout(timer);
      timers.clear();
    };
  }, []);

  return (
    <ToastContext.Provider value={api}>
      <NotificationHistoryContext.Provider value={history}>
        <VisibleToasts.Provider value={toasts}>{children}</VisibleToasts.Provider>
      </NotificationHistoryContext.Provider>
    </ToastContext.Provider>
  );
}

/** 参与工作区布局，给按钮和底部提示留出空间。多条消息在同一区域内滚动。 */
export function ToastStack() {
  const toasts = useContext(VisibleToasts);
  const { dismiss } = useToast();
  return (
    <div className="toast-stack" role="region" aria-label={tr("通知")}>
      {toasts.slice().reverse().map((toast) => (
        <ToastCard key={toast.id} toast={toast} onDismiss={() => dismiss(toast.id)} />
      ))}
    </div>
  );
}

function ToastCard({ toast, onDismiss }: { toast: ToastItem; onDismiss: () => void }) {
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const copyTimerRef = useRef<number | null>(null);
  const role = toast.kind === "error" ? "alert" : "status";
  const copyPayload = [toast.title, toast.message, toast.detail].filter((part) => part !== null).join("\n");

  // 卸载（关闭/被淘汰）时清理 2s 复制态回退定时器（R29 Minor 2）。
  useEffect(
    () => () => {
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const handleCopy = async () => {
    const ok = await copyText(copyPayload);
    setCopyState(ok ? "copied" : "failed");
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null;
      setCopyState("idle");
    }, 2000);
  };

  return (
    <div className={`toast ${toast.kind}`} role={role}>
      <svg className="toast-icon" width="17" height="17" viewBox="0 0 20 20" fill="none"
        stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.65" aria-hidden="true">
        <circle cx="10" cy="10" r="8" />
        <path d={toast.kind === "success" ? "m6.3 10 2.5 2.5 5-5" :
          toast.kind === "info" ? "M10 9v4m0-7v.3" : "M10 6v4.5m0 3v.2"} />
      </svg>
      <div className="toast-body">
        {toast.title !== null && <div className="toast-title">{toast.title}</div>}
        <div className="toast-message">{toast.message}</div>
        {toast.detail !== null && <pre className="toast-detail">{toast.detail}</pre>}
      </div>
      <div className="toast-actions">
        <button type="button" className="btn small ghost" onClick={() => void handleCopy()}>
          {copyState === "copied" ? tr("已复制") : copyState === "failed" ? tr("复制失败") : tr("复制")}
        </button>
        <button
          type="button"
          className="icon-close"
          aria-label={tr("关闭通知")}
          title={tr("关闭通知")}
          onClick={onDismiss}
        >
          ×
        </button>
      </div>
    </div>
  );
}
