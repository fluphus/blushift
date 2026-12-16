import { useCallback, useEffect, useRef, useState } from "react";
import { leaseKindLabel, normalizeDriveId, normalizeLeaseKind } from "../lib/format";
import { discLeaseSnapshot } from "../lib/ipc";
import type { DriveLeaseDto } from "../lib/types";

/**
 * 运行时过滤 + 归一化租约快照。
 *
 * 后端 `disc_lease_snapshot` 的 `drive` 与 `disc://event` 同源编码：Windows `"F"`、
 * Linux `"sr0"`（`commands.rs::format_drive_id`）。旧实现用 `/^[A-Z]$/` 只认 Windows
 * 盘符，Linux 租约会被全部丢弃，导致「同盘占用」提示/置灰失效；这里统一复用
 * `normalizeDriveId`（跨平台唯一实现），并丢弃无法识别的条目。
 */
export function normalizeDriveLeases(snapshot: readonly DriveLeaseDto[]): DriveLeaseDto[] {
  const leases: DriveLeaseDto[] = [];
  for (const lease of snapshot) {
    if (typeof lease?.drive !== "string") continue;
    const drive = normalizeDriveId(lease.drive);
    if (drive === null) continue;
    if (typeof lease.kind !== "string" || !lease.kind) continue;
    const kind = normalizeLeaseKind(lease.kind);
    // Keep the drive busy even when a legacy server omits the display label.
    // Resolve text on access so changing language never triggers another probe.
    leases.push({ ...lease, drive, kind, get kindLabel() { return leaseKindLabel(kind); } });
  }
  return leases;
}

/**
 * 设备租约快照（R78 多光驱并发状态；`disc_lease_snapshot` 为纯内存命令，不访问设备）。
 *
 * - 页面挂载期间每 2s 轮询一次（廉价；播放/抓取/探测的租约变化能及时反映到 UI）；
 * - **审计 D8**：应用内由 `GlobalTaskMonitorProvider` 单例轮询，其它页面用
 *   `useSharedDriveLeases` 消费同一快照（传 `enabled=false` 关闭本地轮询）；只有
 *   脱离 Provider 的独立挂载才启用本 hook 的轮询作为可选 fallback，二者互斥；
 * - `refreshKey` 变化时立即刷新（页面可传 `disc://event` 的 seq，插/弹盘后无需等轮询）；
 * - 轮询失败不弹全局错误（租约状态不是安全边界），保留上一次快照。
 *
 * 用途：光盘页/CD 页/BD 抓取页展示「F: 播放中 + G: 探测中」等并发状态，并对**同盘**
 * 操作置灰/提示冲突（不同盘可并行，不应互相禁用）。
 */
export interface DriveLeasesApi {
  /** 首份快照到达前，不能把空数组当成所有光驱都空闲。 */
  loaded: boolean;
  /** 当前活动租约（按盘符升序）。 */
  leases: DriveLeaseDto[];
  /** 盘符 → 租约（便于 O(1) 查询；无租约的盘不在 map 中）。 */
  byDrive: ReadonlyMap<string, DriveLeaseDto>;
  /** 立即刷新一次（用户操作后调用；失败静默）。 */
  refresh: () => Promise<void>;
}

/**
 * @param refreshKey 变化时立即刷新（插/弹盘事件 seq）。
 * @param pollMs 轮询间隔（默认 2s）。
 * @param enabled 是否允许本 hook 自己启动轮询；默认 `true`。审计 D8：全局单例
 *   （`GlobalTaskMonitorProvider`）已轮询时，其余页面通过
 *   `useSharedDriveLeases` 消费其结果并传 `enabled: false`，保证同一时刻全局只有
 *   一个租约轮询源；仅当组件脱离 Provider 时才以 `enabled: true` 作可选 fallback。
 */
export function useDriveLeases(
  refreshKey?: number,
  pollMs = 2000,
  enabled = true,
): DriveLeasesApi {
  const [snapshot, setLeases] = useState<DriveLeaseDto[] | null>(null);
  const leases = snapshot ?? [];
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    try {
      const snapshot = await discLeaseSnapshot();
      if (!mountedRef.current) return;
      // 防御：仅接受形状合法的项（后端契约变化时不污染 UI）；盘符归一化兼容 Linux `sr0`。
      setLeases(normalizeDriveLeases(snapshot));
    } catch {
      // 读取租约快照失败（命令未注册/IPC 异常）：保留上一次快照，不打扰用户。
    }
  }, []);

  useEffect(() => {
    if (!enabled) return;
    void refresh();
    const timer = window.setInterval(() => {
      void refresh();
    }, Math.max(250, pollMs));
    return () => window.clearInterval(timer);
  }, [enabled, pollMs, refresh]);

  // refreshKey 变化（插/弹盘事件）：立即刷新，不等 2s 轮询。
  useEffect(() => {
    if (!enabled || refreshKey === undefined) return;
    void refresh();
  }, [enabled, refresh, refreshKey]);

  const byDrive = new Map<string, DriveLeaseDto>();
  for (const lease of leases) byDrive.set(lease.drive, lease);

  return { loaded: snapshot !== null, leases, byDrive, refresh };
}
