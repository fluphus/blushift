import { tr } from "../i18n/text.ts";
import { createContext, useCallback, useContext, useMemo, useRef } from "react";
import type { ReactNode } from "react";
import { useDiscEvents } from "../hooks/useDiscEvents";
import type { DiscEventTick } from "../hooks/useDiscEvents";
import { DISC_KIND_LABELS, formatDriveBadge } from "../lib/format";
import {
  cdJobStatus,
  cdRipCancel,
  makemkvRipCancel,
  makemkvRipStatus,
  playerStatus,
  playerStop,
} from "../lib/ipc";
import type { DiscChangeEvent } from "../lib/types";
import { usePlayerEventsContext } from "./PlayerEventsProvider";
import { useToast } from "./Toast";
import type { ToastInput } from "./Toast";

/**
 * 应用级 `disc://event` 订阅（R56：插/弹盘/换盘 watcher 接线）。
 *
 * 事件监听必须与页面卸载解耦（用户可能停留在任意页面）：
 * - 插入：全局 toast「已插入 XX」+ 类型/卷标（可播放提示）；
 * - 弹出：若当前**播放**占用该盘 → 安全 `player_stop()`；若 **CD 抓轨** 或 **BD/DVD 抓取**
 *   正在该盘 → 自动取消对应任务；都给出明确 toast（「光盘已弹出，已安全停止/取消」）。
 * - 光盘页（CD/BD 抓取）通过 {@link useDiscEventsContext} 的 `latest`
 *   自动刷新列表、重新识别插入的盘、清理已弹出盘的旧状态。
 *
 * 监听建立失败不影响命令功能（只是没有自动刷新/提示），错误通过 `listenError` 暴露。
 */

export interface DiscEventsApi {
  /** 最近一条合法事件（`seq` 单调递增，页面按 seq 去重消费）。 */
  latest: DiscEventTick | null;
  listenError: string | null;
  dismissListenError: () => void;
}

const DiscEventsContext = createContext<DiscEventsApi | null>(null);

export function useDiscEventsContext(): DiscEventsApi {
  const api = useContext(DiscEventsContext);
  if (api === null) throw new Error(tr("useDiscEventsContext 必须在 <DiscEventsProvider> 内使用"));
  return api;
}

/** 事件里的光盘类型/卷标文案（识别失败时如实显示「类型未识别」，不猜测）。 */
function describeDisc(event: DiscChangeEvent): string {
  const kind = event.discKind !== undefined ? DISC_KIND_LABELS[event.discKind] : tr("类型未识别");
  const label = event.label !== undefined && event.label !== "" ? `「${event.label}」` : "";
  return `${kind}${label}`;
}

/**
 * 弹盘安全处理：正在播放该盘 → 停止播放；正在抓取该盘 → 取消抓取（CD 与 BD/DVD 都处理）。
 *
 * 三者都是幂等的（后端 `player_stop` / `*_rip_cancel` 幂等），失败只影响提示不抛给调用方。
 */
async function releaseDriveUsers(drive: string): Promise<{
  stoppedPlayback: boolean;
  /** 被安全停止的播放会话 pid（未知为 null；仅用于事件日志补记）。 */
  stoppedPlaybackPid: number | null;
  cancelledRip: boolean;
  cancelledBdRip: boolean;
}> {
  let stoppedPlayback = false;
  let stoppedPlaybackPid: number | null = null;
  try {
    const status = await playerStatus();
    if (status.running && status.mediaDrive === drive) {
      stoppedPlaybackPid = status.pid ?? null;
      await playerStop();
      stoppedPlayback = true;
    }
  } catch {
    // 状态读取/停止失败不阻断抓取侧清理；mpv 自身也会因读盘错误退出。
  }

  let cancelledRip = false;
  try {
    // R125：状态返回**所有**并行任务；弹盘只取消占用该盘的 CD 任务（其它盘不受影响）。
    const status = await cdJobStatus();
    const targets = status.active.filter((active) => active.drive === drive);
    for (const active of targets) {
      await cdRipCancel(active.jobId, active.drive);
      cancelledRip = true;
    }
  } catch {
    // 取消失败（任务刚好结束等）按无任务处理。
  }

  let cancelledBdRip = false;
  try {
    // R125：弹盘只取消 `drive` 匹配的 BD/DVD 抓取（并行其它盘继续）。
    const status = await makemkvRipStatus();
    const targets = status.active.filter((active) => active.drive === drive);
    for (const active of targets) {
      await makemkvRipCancel(active.jobId, active.drive);
      cancelledBdRip = true;
    }
  } catch {
    // 同上：任务刚好结束/状态读取失败按无任务处理。
  }
  return { stoppedPlayback, stoppedPlaybackPid, cancelledRip, cancelledBdRip };
}

/** R87 W-StopEndFile：主动停止的本地补记回调（事件日志用；不驱动播放状态）。 */
type RecordLocalStop = (reason: string, pid: number | null) => void;

/** 处理一条盘片事件（toast + 弹盘时的安全停止/取消）。 */
async function handleDiscChangeEvent(
  event: DiscChangeEvent,
  notify: (input: ToastInput) => void,
  recordLocalStop: RecordLocalStop,
): Promise<void> {
  const drive = event.drive;
  switch (event.kind) {
    case "inserted":
      notify({
        source: "system",
        kind: "success",
        title: tr("已插入光盘"),
        message: tr("光驱 {0} · {1}", formatDriveBadge(drive), describeDisc(event)),
        autoDismissMs: 4000,
      });
      return;
    case "ejected": {
      const { stoppedPlayback, stoppedPlaybackPid, cancelledRip, cancelledBdRip } =
        await releaseDriveUsers(drive);
      if (stoppedPlayback) {
        // R87 W-StopEndFile：弹盘触发的自动安全停止也补记停止原因（pid 未知则显示「pid 未知」）。
        recordLocalStop("eject", stoppedPlaybackPid);
      }
      if (stoppedPlayback || cancelledRip || cancelledBdRip) {
        const actions = [
          stoppedPlayback ? tr("已安全停止播放") : null,
          cancelledRip ? tr("已取消该盘的 CD 抓取任务") : null,
          cancelledBdRip ? tr("已取消该盘的 BD/DVD 抓取任务") : null,
        ]
          .filter((action): action is string => action !== null)
          .join("；");
        notify({
          source: "system",
          kind: "warn",
          title: tr("光盘已弹出"),
          message: tr("光驱 {0} 中的光盘已弹出，{1}。", formatDriveBadge(drive), actions),
        });
      } else {
        notify({
          source: "system",
          kind: "info",
          title: tr("光盘已弹出"),
          message: tr("光驱 {0} 内已无光盘。", formatDriveBadge(drive)),
          autoDismissMs: 4000,
        });
      }
      return;
    }
  }
}

export function DiscEventsProvider({ children }: { children: ReactNode }) {
  const toast = useToast();
  const transientByDrive = useRef(new Map<string, { id?: number }>());
  // R87：PlayerEventsProvider 现位于本 Provider 外层，可补记「弹盘自动停止」的 endFile 日志。
  const { recordLocalStop } = usePlayerEventsContext();
  const handleEvent = useCallback(
    (event: DiscChangeEvent) => {
      if (event.kind === "updated") return;
      const previous = transientByDrive.current.get(event.drive);
      if (previous?.id !== undefined) toast.dismiss(previous.id);
      const current: { id?: number } = {};
      transientByDrive.current.set(event.drive, current);
      void handleDiscChangeEvent(event, (input) => {
        if (input.kind === "warn" || input.kind === "error") {
          toast.push(input);
        } else if (transientByDrive.current.get(event.drive) === current) {
          current.id = toast.push(input);
        }
      }, recordLocalStop);
    },
    [toast, recordLocalStop],
  );
  const { latest, listenError, dismissListenError } = useDiscEvents(handleEvent);

  const api = useMemo<DiscEventsApi>(
    () => ({ latest, listenError, dismissListenError }),
    [latest, listenError, dismissListenError],
  );

  return <DiscEventsContext.Provider value={api}>{children}</DiscEventsContext.Provider>;
}
