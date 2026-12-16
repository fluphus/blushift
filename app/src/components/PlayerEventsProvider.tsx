import { tr } from "../i18n/text.ts";
import { createContext, useCallback, useContext, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { usePlayerEvents } from "../hooks/usePlayerEvents";
import type { PlayerEventEntry } from "../hooks/usePlayerEvents";
import { playerStatus } from "../lib/ipc";
import type { PlayerEvent } from "../lib/types";
import { useToast } from "./Toast";

/**
 * 应用级 `player://event` 订阅（R29 Major 3）。
 *
 * 播放会话是应用级单例，但玩家可能停留在任意页面：事件监听、事件日志与关键事件 toast
 * 必须与页面卸载解耦。`DiscPanel` 启动播放后切页、`PlayerPanel` 卸载/重挂都不会漏事件。
 *
 * pid 过滤（R29 Major 4 / 契约 §6 建议）：`noteSessionPid` 记录当前会话 pid；新会话
 * 替代旧会话时把旧 pid 标记为「已退役」，迟到的旧会话事件（如新 start 关闭旧 mpv 时
 * 异步发出的旧 `exit`）不会驱动 UI 或弹错误 toast。事件日志仍保留原始事件便于诊断。
 */

/** 经 pid / 退役过滤后推给播放页的最新事件（`seq` 单调递增，供 consumer 去重）。 */
export interface PlayerEventTick {
  seq: number;
  at: Date;
  event: PlayerEvent;
}

export interface PlayerEventsApi {
  /** 原始事件日志（最近 30 条，含旧会话迟到事件，供诊断展示）。 */
  entries: PlayerEventEntry[];
  /** 最新一条「当前会话」事件；旧会话迟到事件不会出现在这里。 */
  latest: PlayerEventTick | null;
  listenError: string | null;
  clearEntries: () => void;
  dismissListenError: () => void;
  /**
   * 记录当前会话 pid（来自 `player_start` / `player_status` 返回值）。
   * 传入与当前不同的 pid 时，旧 pid 进入退役集合，其迟到事件此后被忽略。
   */
  noteSessionPid: (pid: number | null) => void;
  /**
   * 标记「新播放会话启动中」：此时旧会话被关闭产生的 `exit`/`endFile` 等终态事件属于
   * 预期内的会话切换，不弹“mpv 已退出”类 toast（`endSessionStart` 结束标记）。
   */
  beginSessionStart: () => void;
  endSessionStart: () => void;
  /**
   * R87 W-StopEndFile：用户主动停止后补记一条 `endFile(reason=…)` 到事件日志。
   *
   * 只写事件日志（`local: true` 标注），不驱动 toast/状态/pid 过滤——它不是 mpv 原生事件：
   * 后端 `player_stop` 先停事件转发线程再 quit，原生 `end-file` 可能来不及转发，日志只有 `exit`。
   */
  recordLocalStop: (reason: string, pid: number | null) => void;
}

/** 退役 pid 集合上限：只用于过滤短时间内的迟到事件。 */
const MAX_RETIRED_PIDS = 8;

const PlayerEventsContext = createContext<PlayerEventsApi | null>(null);

export function usePlayerEventsContext(): PlayerEventsApi {
  const api = useContext(PlayerEventsContext);
  if (api === null) throw new Error(tr("usePlayerEventsContext 必须在 <PlayerEventsProvider> 内使用"));
  return api;
}

export function PlayerEventsProvider({ children }: { children: ReactNode }) {
  const toast = useToast();
  const sessionPidRef = useRef<number | null>(null);
  const retiredPidsRef = useRef<number[]>([]);
  /** 是否有 `player_start` 正在进行（用于抑制旧会话切换产生的终态 toast）。 */
  const startingRef = useRef(false);
  const seqRef = useRef(0);
  const [latest, setLatest] = useState<PlayerEventTick | null>(null);
  /** R78：上一次「仍运行却收到 endFile(error)」/播放失败 toast 的 id（新会话开始时清掉旧错误）。 */
  const playbackErrorToastRef = useRef<number | null>(null);

  /** 清除上一会话遗留的播放失败 toast（R78：旧错误必须随新播放清除）。 */
  const clearStalePlaybackError = useCallback(() => {
    const id = playbackErrorToastRef.current;
    if (id !== null) {
      toast.dismiss(id);
      playbackErrorToastRef.current = null;
    }
  }, [toast]);

  const beginSessionStart = useCallback(() => {
    startingRef.current = true;
    clearStalePlaybackError();
  }, [clearStalePlaybackError]);

  const endSessionStart = useCallback(() => {
    startingRef.current = false;
  }, []);

  /** 把 `pid` 记为当前会话（旧会话 pid 退役）。 */
  const adoptSessionPid = useCallback(
    (pid: number) => {
      const previous = sessionPidRef.current;
      if (previous === pid) return;
      if (previous !== null) {
        retiredPidsRef.current = [...retiredPidsRef.current, previous].slice(-MAX_RETIRED_PIDS);
      }
      // 万一同一个 pid 曾被退役（极端情况），重新采用时必须从退役集合移除。
      retiredPidsRef.current = retiredPidsRef.current.filter((retired) => retired !== pid);
      sessionPidRef.current = pid;
      startingRef.current = false;
      // R78：新会话开始时清掉上一会话遗留的播放失败 toast（旧错误不得残留）。
      clearStalePlaybackError();
    },
    [clearStalePlaybackError],
  );

  const noteSessionPid = useCallback(
    (pid: number | null) => {
      if (pid === null) return;
      adoptSessionPid(pid);
    },
    [adoptSessionPid],
  );

  const handleEvent = useCallback(
    (event: PlayerEvent) => {
      // 旧会话的迟到事件：不驱动 UI、不弹 toast（日志仍由 usePlayerEvents 记录）。
      if (retiredPidsRef.current.includes(event.pid)) return;
      // 只有「活体证据」才把未知 pid 认作新会话；旧会话迟到的 exit/endFile 不能反过来
      // 把当前会话 pid 顶掉（否则新会话后续事件会被错误过滤）。
      const aliveEvidence =
        event.kind === "startFile" || event.kind === "fileLoaded" || event.kind === "discMenuActive";
      const currentPid = sessionPidRef.current;
      // 新会话启动会先关闭旧 mpv：这期间旧会话的 exit/endFile 等终态事件属预期内会话切换，
      // 不弹“mpv 已退出”类 toast、也不推给播放页（原始日志仍保留）。
      if (startingRef.current && !aliveEvidence && currentPid !== null && event.pid === currentPid) {
        return;
      }
      if (currentPid === null) {
        if (aliveEvidence) adoptSessionPid(event.pid);
      } else if (currentPid !== event.pid) {
        if (!aliveEvidence) return;
        adoptSessionPid(event.pid);
      }

      // 关键事件 toast 提升到应用级：切到其它页面也能看到播放失败/退出。
      switch (event.kind) {
        case "endFile":
          if (event.reason === "error") {
            // R78：mpv 仍在运行时的单次 endFile(error)（UHD 菜单加载/内部重启时序）不是
            // 「播放失败」——异步核对 player_status 再提示；仍在运行 → 黄色警告且不标记失败。
            const eventPid = event.pid;
            void (async () => {
              let stillRunning = false;
              try {
                const status = await playerStatus();
                stillRunning = status.running === true && status.pid === eventPid;
              } catch {
                // 状态读取失败：按最保守处理（不改写为致命失败，仅提示原始事件）。
                stillRunning = true;
              }
              if (retiredPidsRef.current.includes(eventPid)) return;
              if (sessionPidRef.current !== eventPid) return;
              if (stillRunning) {
                playbackErrorToastRef.current = toast.push({
                  source: "system",
                  kind: "warn",
                  title: tr("播放器出现加载错误（仍在运行）"),
                  message:
                    event.fileError ??
                    tr("mpv 仍在运行：这通常是 UHD 蓝光/BD-J 菜单加载或内部重启的瞬时错误，不影响继续播放；若画面/声音异常可停止后重试。"),
                  detail: event.fileError ?? undefined,
                });
              } else {
                playbackErrorToastRef.current = toast.pushError(
                  tr("播放失败（mpv 已退出）"),
                  event.fileError ?? tr("mpv 未提供错误详情。"),
                  undefined,
                  "system",
                );
              }
            })();
          }
          break;
        case "exit":
          toast.push({
            source: "system",
            kind: "info",
            title: tr("mpv 已退出"),
            message:
              event.code === null ? tr("退出码未知（正常关窗或异常退出）") : tr("退出码 {0}", event.code),
          });
          break;
        default:
          break;
      }

      seqRef.current += 1;
      setLatest({ seq: seqRef.current, at: new Date(), event });
    },
    [adoptSessionPid, toast],
  );

  const {
    entries,
    listenError,
    clearEntries,
    dismissListenError,
    appendLocalEvent,
  } = usePlayerEvents(handleEvent);

  /** R87 W-StopEndFile：主动停止 → 事件日志补记 endFile（`local: true`，不参与 toast/状态机）。 */
  const recordLocalStop = useCallback(
    (reason: string, pid: number | null) => {
      appendLocalEvent({
        kind: "endFile",
        reason,
        playlistEntryId: null,
        fileError: null,
        // pid 0 = 未知（例如从弹盘事件路径自动停止，拿不到会话 pid）；展示层会显示「pid 未知」。
        pid: pid ?? 0,
        local: true,
      });
    },
    [appendLocalEvent],
  );

  const api = useMemo<PlayerEventsApi>(
    () => ({
      entries,
      latest,
      listenError,
      clearEntries,
      dismissListenError,
      noteSessionPid,
      beginSessionStart,
      endSessionStart,
      recordLocalStop,
    }),
    [
      entries,
      latest,
      listenError,
      clearEntries,
      dismissListenError,
      noteSessionPid,
      beginSessionStart,
      endSessionStart,
      recordLocalStop,
    ],
  );

  return <PlayerEventsContext.Provider value={api}>{children}</PlayerEventsContext.Provider>;
}
