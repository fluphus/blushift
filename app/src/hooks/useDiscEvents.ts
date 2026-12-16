import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { normalizeDriveId } from "../lib/format";
import { DISC_EVENT, toErrorMessage } from "../lib/ipc";
import type { DiscChangeEvent, DiscChangeKind, DiscKind } from "../lib/types";

/** 经运行时校验后的最新事件（`seq` 单调递增，供 consumer 去重）。 */
export interface DiscEventTick {
  seq: number;
  at: Date;
  event: DiscChangeEvent;
}

const KNOWN_KINDS: ReadonlySet<DiscChangeKind> = new Set<DiscChangeKind>([
  "inserted",
  "ejected",
  "updated",
]);

const KNOWN_DISC_KINDS: ReadonlySet<DiscKind> = new Set<DiscKind>([
  "data",
  "audioCd",
  "dvd",
  "bluRay",
  "uhdBluRay",
  "blankMedia",
  "unknown",
]);

/**
 * 运行时校验并归一化 payload（事件来自后端，但仍做防御：坏 payload 不进入状态）。
 *
 * 后端 `disc://event` 的 `drive` 对外编码与 `disc_list_drives` 一致：Windows `"F"`、
 * Linux `"sr0"`（`disc/mod.rs::serialize_drive_letter`）。旧实现用 `/^[A-Z]$/` 只认
 * Windows 盘符，Linux 事件会被全部静默丢弃；这里统一复用 `normalizeDriveId`，
 * 同时把大小写/`/dev/srN` 等防御性写法归一化为 canonical ID。
 */
export function normalizeDiscChangeEvent(value: unknown): DiscChangeEvent | null {
  if (typeof value !== "object" || value === null) return null;
  const candidate = value as Record<string, unknown>;
  const kind = candidate.kind;
  if (typeof kind !== "string" || !KNOWN_KINDS.has(kind as DiscChangeKind)) return null;
  const drive = typeof candidate.drive === "string" ? normalizeDriveId(candidate.drive) : null;
  if (drive === null) return null;
  const discKind = candidate.discKind;
  if (
    discKind !== undefined &&
    (typeof discKind !== "string" || !KNOWN_DISC_KINDS.has(discKind as DiscKind))
  ) {
    return null;
  }
  const label = candidate.label;
  if (label !== undefined && typeof label !== "string") return null;
  const at = candidate.at;
  if (typeof at !== "string") return null;

  const event: DiscChangeEvent = { kind: kind as DiscChangeKind, drive, at };
  if (discKind !== undefined) event.discKind = discKind as DiscKind;
  if (label !== undefined) event.label = label;
  return event;
}

export interface UseDiscEventsResult {
  /** 最近一条合法事件（null = 尚未收到）；`seq` 供 consumer 去重。 */
  latest: DiscEventTick | null;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 关闭监听错误提示（不再重试监听，重挂载后会重建）。 */
  dismissListenError: () => void;
}

/**
 * 监听后端 `disc://event`（R56：插/弹盘/换盘 watcher）。
 *
 * - 组件卸载时调用 `unlisten()`（契约要求），StrictMode 双挂载安全；
 * - payload 做运行时校验（未知 kind/非法盘符直接丢弃，不污染 UI 状态）；
 * - `onEvent` 通过 ref 转发（监听只建立一次），最新事件同时以 `latest` 暴露给页面去重消费。
 */
export function useDiscEvents(
  onEvent?: (event: DiscChangeEvent) => void,
): UseDiscEventsResult {
  const [latest, setLatest] = useState<DiscEventTick | null>(null);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;
  const seqRef = useRef(0);

  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let disposed = false;
    let unlisten: UnlistenFn | null = null;

    listen<unknown>(DISC_EVENT, (incoming) => {
      if (disposed) return;
      const payload = normalizeDiscChangeEvent(incoming.payload);
      if (payload === null) return;
      seqRef.current += 1;
      setLatest({ seq: seqRef.current, at: new Date(), event: payload });
      onEventRef.current?.(payload);
    })
      .then((stop) => {
        if (disposed) {
          // 组件在 listen resolve 前已卸载：立即注销，防止泄漏。
          stop();
        } else {
          unlisten = stop;
        }
      })
      .catch((error: unknown) => {
        if (!disposed) setListenError(toErrorMessage(error));
      });

    return () => {
      disposed = true;
      if (unlisten !== null) unlisten();
    };
  }, []);

  const dismissListenError = useCallback(() => setListenError(null), []);

  return { latest, listenError, dismissListenError };
}
