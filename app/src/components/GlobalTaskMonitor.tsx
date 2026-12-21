import { notifyCaptureHistoryChanged } from "../hooks/useCaptureHistoryRevision";
import { tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
} from "react";
import type { ReactNode } from "react";
import { useBdRipProgress } from "../hooks/useBdRipProgress";
import { useCdProgress } from "../hooks/useCdProgress";
import { useDiscProbeProgress } from "../hooks/useDiscProbeProgress";
import { useDriveLeases } from "../hooks/useDriveLeases";
import type { DriveLeasesApi } from "../hooks/useDriveLeases";
import { useMakemkvBackupProgress } from "../hooks/useMakemkvBackupProgress";
import { bdPhaseLabel, discProbePhaseLabel } from "../lib/bdrip";
import { cdPhaseLabel } from "../lib/cd";
import { formatDriveBadge } from "../lib/format";
import {
  cdJobStatus,
  cdRipCancel,
  discProbeCancel,
  discProbeStatus,
  makemkvBackupCancel,
  makemkvBackupStatus,
  makemkvRipCancel,
  makemkvRipStatus,
  playerStatus,
} from "../lib/ipc";
import {
  bdRipActiveScopes,
  EMPTY_BD_RIP_JOBS,
  EMPTY_CD_RIP_JOBS,
  isBdRipTerminalPhase,
  isCdRipTerminalPhase,
  normalizeDriveLetter,
} from "../lib/parallelRipJobs";
import type { BdRipJobsAction } from "../lib/parallelRipJobs";
import {
  advanceRipRate,
  clampRipPercent,
  describeRipRate,
  parseRipStartedAtMs,
} from "../lib/ripRate";
import type {
  RipRateDisplay, RipRateInput, RipRateStats, RipRateWindow,
} from "../lib/ripRate";
import type {
  BdRipJobStatusDto,
  CdJobStatusDto,
  DiscProbeActiveDto,
  DiscProbeStatusDto,
  DriveLeaseDto,
  MakemkvBackupActiveDto,
  MakemkvBackupEventDto,
  MakemkvBackupJobStatusDto,
  MakemkvBackupLastJobDto,
} from "../lib/types";
import {
  bdRipSnapshotReducer,
  cdRipSnapshotReducer,
  subscribeWebUiTaskSnapshot,
} from "../lib/webUiTaskSnapshot";
import { useDiscEventsContext } from "./DiscEventsProvider";
import { usePlayerEventsContext } from "./PlayerEventsProvider";
import { useToast } from "./Toast";

/**
 * Blushift 品牌字母 `f` 的全局状态枚举（驱动闪烁颜色与节奏）。
 *
 * 优先级：error > warn > ripping > probing > playing > idle
 */
export type BlushiftBrandState =
  | "idle"
  | "playing"
  | "probing"
  | "ripping"
  | "warn"
  | "error";

export type GlobalTargetSection =
  | "disc"
  | "play"
  | "rip"
  | "makemkv"
  | "cd"
  | "deps"
  | "logs";

/** 侧栏中按任务独立展示的抓轨或备份信息。 */
export interface GlobalActiveRipItem {
  /** 唯一任务键（jobId）。 */
  jobId: string;
  /** 物理光驱盘符（如 "F"）；ISO/目录源为 null。 */
  drive: string | null;
  /** 展示用盘符或来源短标签（如 "F:" 或 "ISO/目录"）。 */
  driveBadge: string;
  /** 任务类型。 */
  kind: "bdRip" | "cdRip" | "backup";
  /** 任务类型短标签。 */
  kindLabel: string;
  /** 当前阶段可读标签。 */
  phaseLabel: string;
  /** 子进度补充（如 "标题 2/5" 或 "音轨 03"）。 */
  subLabel: string | null;
  /** 整体百分比 0..100。 */
  percent: number;
  /** 速度统计原始结构。 */
  rateStats: RipRateStats;
  /** 速度统计展示结构（live / stage / terminal）。 */
  rateDisplay: RipRateDisplay;
  /** 是否处于停滞/重试警告态。 */
  stalled: boolean;
  /** 仅当前任务的停止请求在途。 */
  cancelBusy: boolean;
}

export interface GlobalTaskMonitorApi {
  /** 当前所有并发抓轨/整盘备份任务（按盘符升序）。 */
  activeRips: GlobalActiveRipItem[];
  /** 当前所有并发标题探测任务。 */
  activeProbes: DiscProbeActiveDto[];
  /** 设备租约快照（全应用共享，避免多处重复轮询）。 */
  leasesLoaded: boolean;
  leases: DriveLeaseDto[];
  leasesByDrive: ReadonlyMap<string, DriveLeaseDto>;
  refreshLeases: () => Promise<void>;
  /** 品牌字母 `f` 的实时状态与可读说明。 */
  brandState: BlushiftBrandState;
  brandReason: string;
  /** 清除全局故障指示（用户已知晓失败结果时）。 */
  acknowledgeBrandError: () => void;
  /** 复用抓取页的启动回执和紧随其后的状态读数，不发起额外轮询。 */
  noteBdRipJob: (action: Extract<BdRipJobsAction, { type: "started" | "syncActive" | "syncLast" }>) => void;
  /** 页面局部瞬态任务计数（如光盘页探测/SCSI 自检进行中），驱动 `probing` 指示。 */
  beginLocalProbe: () => () => void;
  /** 按单任务精确取消抓轨/备份（多盘并行互不影响）。 */
  cancelRipItem: (item: GlobalActiveRipItem) => Promise<void>;
  /** 按 probeId 精确取消某盘的标题探测。 */
  cancelProbeById: (probeId: string) => Promise<void>;
}

const GlobalTaskMonitorContext = createContext<GlobalTaskMonitorApi | null>(null);

export function useGlobalTaskMonitor(): GlobalTaskMonitorApi {
  const ctx = useContext(GlobalTaskMonitorContext);
  if (ctx === null) {
    throw new Error(tr("useGlobalTaskMonitor 必须在 <GlobalTaskMonitorProvider> 内使用"));
  }
  return ctx;
}

export function useOptionalGlobalTaskMonitor(): GlobalTaskMonitorApi | null {
  return useContext(GlobalTaskMonitorContext);
}

/**
 * 设备租约快照的**单一轮询源**入口（审计 D8）。
 *
 * - Provider 存在时（正常应用）：直接消费 `GlobalTaskMonitorProvider` 内唯一的 2s
 *   轮询结果与 `refreshLeases`，本 hook 关闭自己的轮询（`enabled=false`）——同一时刻
 *   全局只有一个 `disc_lease_snapshot` 轮询源；
 * - 组件脱离 Provider（独立挂载/单测）：才启用本地 `useDriveLeases` 轮询作为可选
 *   fallback；两种模式互斥，绝不并行双轮询；
 * - 语义与 `useDriveLeases` 完全一致（`leases`/`byDrive`/`refresh`），调用方无感。
 */
export function useSharedDriveLeases(
  refreshKey?: number,
  pollMs = 2000,
): DriveLeasesApi {
  const monitor = useOptionalGlobalTaskMonitor();
  const fallback = useDriveLeases(refreshKey, pollMs, monitor === null);
  if (monitor === null) return fallback;
  return {
    loaded: monitor.leasesLoaded,
    leases: monitor.leases,
    byDrive: monitor.leasesByDrive,
    refresh: monitor.refreshLeases,
  };
}

function isBackupTerminal(phase: string): boolean {
  return phase === "done" || phase === "failed" || phase === "cancelled";
}

function isProbeTerminal(phase: string): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

function backupPhaseLabel(phase: string): string {
  switch (phase) {
    case "starting":
      return tr("准备中");
    case "backup":
      return tr("整盘备份");
    case "hk":
      return tr("等待密钥");
    case "warning":
      return tr("告警等待");
    case "done":
      return tr("已完成");
    case "failed":
      return tr("失败");
    case "cancelled":
      return tr("已取消");
    default:
      return phase;
  }
}

export function GlobalTaskMonitorProvider({ children }: { children: ReactNode }) {
  const toast = useToast();
  const { latest: discEvent } = useDiscEventsContext();
  const { latest: playerEvent } = usePlayerEventsContext();
  const {
    leases, byDrive: leasesByDrive, loaded: leasesLoaded, refresh: refreshLeases,
  } = useDriveLeases(discEvent?.seq, 2000);

  // ─── 1. BD/DVD 多盘并发抓取状态 ────────────────────────────────────────
  const [bdJobs, dispatchBdJobs] = useReducer(bdRipSnapshotReducer, EMPTY_BD_RIP_JOBS);
  // ─── 2. CD 多盘并发抓取状态 ────────────────────────────────────────────
  const [cdJobs, dispatchCdJobs] = useReducer(cdRipSnapshotReducer, EMPTY_CD_RIP_JOBS);
  // ─── 3. MakeMKV 整盘备份状态 ───────────────────────────────────────────
  const [backupActive, setBackupActive] = useState<MakemkvBackupActiveDto | null>(null);
  const [backupEvent, setBackupEvent] = useState<MakemkvBackupEventDto | null>(null);
  const [backupLast, setBackupLast] = useState<MakemkvBackupLastJobDto | null>(null);
  // ─── 4. 多盘并发标题探测状态 ───────────────────────────────────────────
  const [probesById, setProbesById] = useState<Record<string, DiscProbeActiveDto>>({});
  // ─── 5. 播放器运行态 + 局部探测计数 + 取消忙碌集 ───────────────────────
  const [playerRunning, setPlayerRunning] = useState(false);
  const [localProbeCount, setLocalProbeCount] = useState(0);
  const [cancellingJobs, setCancellingJobs] = useState<ReadonlySet<string>>(() => new Set());
  const [ackedErrorAt, setAckedErrorAt] = useState<number>(0);

  const mountedRef = useRef(true);
  const startedAtByJobRef = useRef<Map<string, number>>(new Map());
  const samplesByJobRef = useRef(new Map<string, RipRateWindow>());
  const handledDiscSeqRef = useRef(-1);
  const taskSnapshotRevisionRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const beginLocalProbe = useCallback(() => {
    setLocalProbeCount((c) => c + 1);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      setLocalProbeCount((c) => Math.max(0, c - 1));
    };
  }, []);

  // ─── 同步后端快照（挂载、任务阶段切换、WebUI 断流恢复）──────────────────
  const rememberStartTimes = useCallback((jobs: readonly { jobId: string; startedAt: string }[]) => {
    for (const job of jobs) {
      const ms = parseRipStartedAtMs(job.startedAt);
      if (ms !== null) startedAtByJobRef.current.set(job.jobId, ms);
    }
  }, []);

  const syncStatus = useCallback(async <T,>(
    read: () => Promise<T>,
    apply: (status: T, requestedAt: number) => void,
  ) => {
    const revision = taskSnapshotRevisionRef.current;
    const requestedAt = Date.now();
    try {
      const status = await read();
      if (mountedRef.current && taskSnapshotRevisionRef.current === revision) {
        apply(status, requestedAt);
      }
    } catch {
      // 读失败时保留现有状态。
    }
  }, []);

  const applyBdStatus = useCallback((status: BdRipJobStatusDto, now: number) => {
    rememberStartTimes(status.active);
    dispatchBdJobs({ type: "sync", ...status, now });
  }, [rememberStartTimes]);

  const applyCdStatus = useCallback((status: CdJobStatusDto, now: number) => {
    rememberStartTimes(status.active);
    dispatchCdJobs({ type: "sync", ...status, now });
  }, [rememberStartTimes]);

  const applyBackupStatus = useCallback(({ active, last }: MakemkvBackupJobStatusDto) => {
    if (active !== null) rememberStartTimes([active]);
    setBackupActive(active);
    setBackupLast(last);
  }, [rememberStartTimes]);

  const applyProbeStatus = useCallback(({ probes }: DiscProbeStatusDto) => {
    const next: Record<string, DiscProbeActiveDto> = {};
    for (const probe of probes) {
      if (!isProbeTerminal(probe.phase)) next[probe.probeId] = probe;
    }
    setProbesById(next);
  }, []);

  const syncPlayerStatus = useCallback(
    () => syncStatus(playerStatus, (status) => setPlayerRunning(status.running === true)),
    [syncStatus],
  );

  const syncAllStatuses = useCallback(() => Promise.all([
    syncStatus(makemkvRipStatus, applyBdStatus),
    syncStatus(cdJobStatus, applyCdStatus),
    syncStatus(makemkvBackupStatus, (status) => {
      applyBackupStatus(status);
      if (status.active === null) setBackupEvent(null);
    }),
    syncStatus(discProbeStatus, applyProbeStatus),
    syncPlayerStatus(),
  ]), [applyBackupStatus, applyBdStatus, applyCdStatus, applyProbeStatus, syncPlayerStatus, syncStatus]);

  useEffect(() => {
    void syncAllStatuses();
  }, [syncAllStatuses]);

  useEffect(() => subscribeWebUiTaskSnapshot(({ status, requestedAt }) => {
    taskSnapshotRevisionRef.current += 1;
    rememberStartTimes([...status.makemkvRip.active, ...status.cdJob.active]);
    dispatchBdJobs({ type: "webUiSnapshot", status: status.makemkvRip, requestedAt });
    dispatchCdJobs({ type: "webUiSnapshot", status: status.cdJob, requestedAt });
    applyBackupStatus(status.backup);
    setBackupEvent(null);
    applyProbeStatus(status.discProbe);
    void syncPlayerStatus();
  }), [applyBackupStatus, applyProbeStatus, rememberStartTimes, syncPlayerStatus]);

  // 播放器事件变化时校准播放运行态
  useEffect(() => {
    if (playerEvent === null) return;
    const kind = playerEvent.event.kind;
    if (kind === "startFile" || kind === "fileLoaded" || kind === "discMenuActive") {
      setPlayerRunning(true);
    } else if (kind === "exit" || kind === "shutdown") {
      setPlayerRunning(false);
    }
  }, [playerEvent]);

  // 弹盘事件时按盘清理对应槽位
  useEffect(() => {
    if (discEvent === null || discEvent.seq === handledDiscSeqRef.current) return;
    handledDiscSeqRef.current = discEvent.seq;
    const ev = discEvent.event;
    if (ev.kind === "ejected") {
      const letter = normalizeDriveLetter(ev.drive);
      if (letter !== null) {
        dispatchBdJobs({ type: "eject", key: `disc:${letter}`, now: Date.now() });
        dispatchCdJobs({ type: "eject", drive: letter, now: Date.now() });
      }
      void syncAllStatuses();
    }
  }, [discEvent, syncAllStatuses]);

  // ─── 实时事件订阅（跨全页面常驻）────────────────────────────────────────
  useBdRipProgress((event) => {
    const now = Date.now();
    if (!startedAtByJobRef.current.has(event.jobId)) {
      const parsed = parseRipStartedAtMs(event.at);
      startedAtByJobRef.current.set(event.jobId, parsed ?? now);
    }
    dispatchBdJobs({ type: "event", event, now });
    const terminal = isBdRipTerminalPhase(event.phase);
    if (terminal || event.phase === "starting") {
      void syncStatus(makemkvRipStatus, applyBdStatus);
    }
    if (terminal) {
      notifyCaptureHistoryChanged();
      void refreshLeases();
    }
  });

  useCdProgress((event) => {
    const now = Date.now();
    if (!startedAtByJobRef.current.has(event.jobId)) {
      const parsed = parseRipStartedAtMs(event.at);
      startedAtByJobRef.current.set(event.jobId, parsed ?? now);
    }
    dispatchCdJobs({ type: "event", event, now });
    const terminal = isCdRipTerminalPhase(event.phase);
    if (terminal || event.phase === "probing") {
      void syncStatus(cdJobStatus, applyCdStatus);
    }
    if (terminal) {
      notifyCaptureHistoryChanged();
      void refreshLeases();
    }
  });

  useMakemkvBackupProgress((event) => {
    const now = Date.now();
    if (!startedAtByJobRef.current.has(event.jobId)) {
      const parsed = parseRipStartedAtMs(event.at);
      startedAtByJobRef.current.set(event.jobId, parsed ?? now);
    }
    setBackupEvent(event);
    const terminal = isBackupTerminal(event.phase);
    if (terminal || backupActive?.jobId !== event.jobId) {
      void syncStatus(makemkvBackupStatus, applyBackupStatus);
    }
    if (terminal) {
      notifyCaptureHistoryChanged();
      void refreshLeases();
    }
  });

  useDiscProbeProgress((event) => {
    setProbesById((prev) => {
      if (isProbeTerminal(event.phase)) {
        if (!(event.probeId in prev)) return prev;
        const next = { ...prev };
        delete next[event.probeId];
        return next;
      }
      return {
        ...prev,
        [event.probeId]: {
          probeId: event.probeId,
          drive: event.drive,
          elapsedMs: event.elapsedMs,
          phase: event.phase,
          message: event.message,
        },
      };
    });
  });

  // ─── 活动抓轨集合判定 + 500ms 平滑时钟 ───────────────────────────────────
  const activeBdScopes = useMemo(() => bdRipActiveScopes(bdJobs), [bdJobs]);
  const activeCdScopes = useMemo(
    () =>
      Object.values(cdJobs.byDrive)
        .filter((job) => job.jobId !== null && job.terminal === null)
        .sort((a, b) => a.drive.localeCompare(b.drive)),
    [cdJobs],
  );
  const isBackupRunning = useMemo(() => {
    if (backupEvent !== null && isBackupTerminal(backupEvent.phase)) return false;
    return backupActive !== null || (backupEvent !== null && !isBackupTerminal(backupEvent.phase));
  }, [backupActive, backupEvent]);

  const hasAnyActiveRip =
    activeBdScopes.length > 0 || activeCdScopes.length > 0 || isBackupRunning;

  const [clock, setClock] = useState(() => Date.now());
  useEffect(() => {
    if (!hasAnyActiveRip) return;
    setClock(Date.now());
    const timer = window.setInterval(() => setClock(Date.now()), 500);
    return () => window.clearInterval(timer);
  }, [hasAnyActiveRip]);

  // ─── 构建并发抓轨实时速度与进度列表（每台光驱独立窗口）────────────────────
  const { activeRips, windows } = useMemo(() => {
    const nowMs = Math.max(clock, Date.now());
    const items: GlobalActiveRipItem[] = [];
    const windows = new Map<string, RipRateWindow>();
    function sample(jobId: string, input: RipRateInput) {
      const next = advanceRipRate(input, samplesByJobRef.current.get(jobId));
      windows.set(jobId, next);
      return { rateStats: next.stats, rateDisplay: describeRipRate(next.stats, false) };
    }

    // 1) BD/DVD 并发抓取槽位
    for (const scope of activeBdScopes) {
      const jobId = scope.jobId;
      if (jobId === null) continue;
      const ev = scope.progress?.jobId === jobId ? scope.progress : null;
      const snap = scope.active?.jobId === jobId ? scope.active : null;
      const phase = ev?.phase ?? snap?.phase ?? scope.phase ?? "ripping";
      const percent = clampRipPercent(ev?.percent ?? snap?.percent ?? scope.percent);
      const status = ev ?? snap;
      const stalled = Boolean(status?.stalled || status?.hkStalled);
      const round = ev?.round ?? snap?.round ?? null;
      const mediaKind = scope.rate?.mediaKind ?? "unknown";
      // 后端失败重跑的标题集合可能已变，不把原始标题大小套到新的进度上。
      const sizes = (round ?? 0) > 0 ? undefined : scope.rate;
      const startedAtMs =
        scope.rate?.startedAtMs ??
        startedAtByJobRef.current.get(jobId) ??
        parseRipStartedAtMs(snap?.startedAt ?? null);

      const input = {
        mediaKind,
        phase,
        terminal: false,
        nowMs,
        startedAtMs,
        percent,
        round,
        totalBytes: sizes?.totalBytes,
        titleSizes: sizes?.titleSizes,
        stalled,
      };

      const titleIdx = ev?.titleIndex ?? snap?.titleIndex ?? null;
      const titleCnt = ev?.titleCount ?? snap?.titleCount ?? null;
      const subLabel =
        titleIdx !== null && titleCnt !== null && titleCnt > 0
          ? tr("标题 {0}/{1}", titleIdx + 1, titleCnt)
          : ev?.titleId !== null && ev?.titleId !== undefined
            ? `#${ev.titleId}`
            : null;

      const drive = scope.drive;
      const kindLabel =
        mediaKind === "uhd_blu_ray"
          ? tr("UHD 抓取")
          : mediaKind === "dvd"
            ? tr("DVD 抓取")
            : mediaKind === "blu_ray" ? tr("蓝光抓取") : tr("视频抓取");

      items.push({
        jobId,
        drive,
        driveBadge: drive !== null ? formatDriveBadge(drive) : tr("镜像/目录"),
        kind: "bdRip",
        kindLabel,
        phaseLabel: bdPhaseLabel(phase),
        subLabel,
        percent,
        ...sample(jobId, input),
        stalled,
        cancelBusy: cancellingJobs.has(jobId),
      });
    }

    // 2) CD 并发抓轨槽位
    for (const scope of activeCdScopes) {
      const jobId = scope.jobId;
      if (jobId === null) continue;
      const ev = scope.progress?.jobId === jobId ? scope.progress : null;
      const snap = scope.active?.jobId === jobId ? scope.active : null;
      const phase = ev?.phase ?? snap?.phase ?? scope.phase ?? "reading";
      const percent = clampRipPercent(ev?.percent ?? snap?.percent ?? scope.percent);
      const framesRead = ev?.framesRead ?? snap?.framesRead ?? null;
      const framesTotal = ev?.framesTotal ?? snap?.framesTotal ?? null;
      const round = ev?.round ?? snap?.round ?? null;
      const stallSeconds = (ev ?? snap)?.stallSeconds ?? null;
      const stalled = stallSeconds !== null && stallSeconds > 0;
      const startedAtMs =
        startedAtByJobRef.current.get(jobId) ??
        parseRipStartedAtMs(snap?.startedAt ?? null);

      const input = {
        mediaKind: "cd" as const,
        phase,
        terminal: false,
        nowMs,
        startedAtMs,
        percent,
        round,
        framesRead,
        framesTotal,
        stalled,
      };

      const track = ev?.track ?? snap?.track ?? null;
      const subLabel = track !== null ? tr("音轨 {0}", String(track).padStart(2, "0")) : null;
      const drive = normalizeDriveLetter(scope.drive);

      items.push({
        jobId,
        drive,
        driveBadge: drive !== null ? formatDriveBadge(drive) : "CD",
        kind: "cdRip",
        kindLabel: tr("CD 抓轨"),
        phaseLabel: cdPhaseLabel(phase),
        subLabel,
        percent,
        ...sample(jobId, input),
        stalled,
        cancelBusy: cancellingJobs.has(jobId),
      });
    }

    // 3) MakeMKV 整盘备份槽位
    if (isBackupRunning) {
      const jobId = backupEvent?.jobId ?? backupActive?.jobId ?? null;
      if (jobId !== null) {
        const snapshot = backupActive?.jobId === jobId ? backupActive : null;
        const rawPhase = backupEvent?.phase ?? snapshot?.phase ?? "backup";
        const ratePhase = rawPhase === "backup" ? "ripping" : String(rawPhase);
        const percent = clampRipPercent(backupEvent?.percent ?? snapshot?.percent ?? 0);
        const status = backupEvent ?? snapshot;
        const stalled = Boolean(status?.stalled || status?.hkStalled);
        const startedAtMs =
          startedAtByJobRef.current.get(jobId) ??
          parseRipStartedAtMs(snapshot?.startedAt ?? null);

        const input = {
          mediaKind: "unknown" as const,
          phase: ratePhase,
          terminal: false,
          nowMs,
          startedAtMs,
          percent,
          stalled,
        };
        const drive = normalizeDriveLetter(snapshot?.drive ?? null);

        items.push({
          jobId,
          drive,
          driveBadge: drive !== null ? formatDriveBadge(drive) : (snapshot?.source ?? tr("整盘")),
          kind: "backup",
          kindLabel: tr("整盘备份"),
          phaseLabel: backupPhaseLabel(String(rawPhase)),
          subLabel: snapshot?.decrypt ? tr("解密备份") : null,
          percent,
          ...sample(jobId, input),
          stalled,
          cancelBusy: cancellingJobs.has(jobId),
        });
      }
    }

    items.sort((left, right) => left.driveBadge.localeCompare(right.driveBadge));
    return { activeRips: items, windows };
  }, [uiLanguage(),
    activeBdScopes,
    activeCdScopes,
    backupActive,
    backupEvent,
    cancellingJobs,
    clock,
    isBackupRunning,
  ]);

  // 仅在提交渲染后替换历史，避免重复渲染或废弃渲染污染采样。
  useEffect(() => {
    for (const id of samplesByJobRef.current.keys()) {
      if (!windows.has(id)) {
        startedAtByJobRef.current.delete(id);
      }
    }
    samplesByJobRef.current = windows;
  }, [windows]);

  const activeProbes = useMemo(
    () =>
      Object.values(probesById).sort((a, b) =>
        (a.drive ?? "~").localeCompare(b.drive ?? "~"),
      ),
    [probesById],
  );

  // ─── 计算 Blushift 品牌字母 `f` 的状态与说明 ─────────────────────────────
  const { brandState, brandReason } = useMemo<{
    brandState: BlushiftBrandState;
    brandReason: string;
  }>(() => {
    // 检查未确认的最近失败终态（排除用户主动取消与 partial）
    let latestFailMs = 0;
    let latestFailDesc = "";

    for (const scope of Object.values(bdJobs.byScope)) {
      if (scope.jobId !== null && scope.terminal === null) continue;
      const last = scope.last;
      if (
        last !== null &&
        !last.ok &&
        last.error?.code !== "MAKEMKV_CANCELLED" &&
        last.result?.status !== "partial" &&
        last.result?.status !== "cancelled"
      ) {
        const ts = Date.parse(last.finishedAt) || scope.updatedAt || 1;
        if (ts > ackedErrorAt && ts >= latestFailMs) {
          latestFailMs = ts;
          latestFailDesc = tr("{0}抓取失败 ({1})", last.drive ? `${formatDriveBadge(last.drive)} ` : "", last.error?.code ?? "ERROR");
        }
      }
    }

    for (const scope of Object.values(cdJobs.byDrive)) {
      if (scope.jobId !== null && scope.terminal === null) continue;
      const last = scope.last;
      if (last !== null && !last.ok && last.error?.code !== "CD_CANCELLED") {
        const ts = Date.parse(last.finishedAt) || scope.updatedAt || 1;
        if (ts > ackedErrorAt && ts >= latestFailMs) {
          latestFailMs = ts;
          latestFailDesc = tr("{0} CD 抓轨失败 ({1})", formatDriveBadge(last.drive), last.error?.code ?? "ERROR");
        }
      }
    }

    if (!isBackupRunning && backupLast !== null && !backupLast.ok) {
      if (backupLast.result?.status !== "cancelled" && backupLast.error?.code !== "MAKEMKV_CANCELLED") {
        const ts = Date.parse(backupLast.finishedAt) || 1;
        if (ts > ackedErrorAt && ts >= latestFailMs) {
          latestFailMs = ts;
          latestFailDesc = tr("整盘备份失败 ({0})", backupLast.error?.code ?? "ERROR");
        }
      }
    }

    if (latestFailMs > 0) {
      return { brandState: "error", brandReason: latestFailDesc };
    }

    // 停滞 / 重试 / 租约残留警告
    const stalledRip = activeRips.find((r) => r.stalled);
    if (stalledRip !== undefined) {
      return {
        brandState: "warn",
        brandReason: tr("{0} {1}出现读盘/密钥停滞", stalledRip.driveBadge, stalledRip.kindLabel),
      };
    }
    const stalledProbe = activeProbes.find(
      (p) => p.phase === "stallDetected" || p.phase === "retrying" || p.phase === "hk",
    );
    if (stalledProbe !== undefined) {
      return {
        brandState: "warn",
        brandReason: tr("{0}探测{1}", stalledProbe.drive ? `${formatDriveBadge(stalledProbe.drive)} ` : "", discProbePhaseLabel(stalledProbe.phase)),
      };
    }
    const staleLease = leases.find((l) => l.stale);
    if (staleLease !== undefined) {
      return {
        brandState: "warn",
        brandReason: tr("{0} 检测到残留占用记录", formatDriveBadge(staleLease.drive)),
      };
    }

    // 抓轨 / 备份进行中
    if (activeRips.length > 0) {
      const drivesText = activeRips.map((r) => r.driveBadge).join(" / ");
      return {
        brandState: "ripping",
        brandReason:
          activeRips.length > 1
            ? tr("{0} 台设备并发抓轨 ({1})", activeRips.length, drivesText)
            : tr("{0} {1}进行中", drivesText, activeRips[0].kindLabel),
      };
    }

    // 后台任务和刚启动的任务可能只有光驱占用信息，尚无前台进度事件。
    const busy = leases.find(({ kind }) => kind === "bdRip" || kind === "cdRip" || kind === "backup");
    if (busy) {
      return {
        brandState: "ripping",
        brandReason: tr("{0} {1}进行中", formatDriveBadge(busy.drive), busy.kindLabel),
      };
    }

    // 探测 / 自检 / 准备中
    const probeLease = leases.find((l) => l.kind === "probe");
    if (activeProbes.length > 0 || probeLease !== undefined || localProbeCount > 0) {
      const target =
        activeProbes[0]?.drive ??
        probeLease?.drive ??
        null;
      return {
        brandState: "probing",
        brandReason:
          target !== null ? tr("{0} 正在探测/诊断", formatDriveBadge(target)) : tr("正在探测盘片或硬件状态"),
      };
    }

    // 播放中
    const playLease = leases.find((l) => l.kind === "playback");
    if (playerRunning || playLease !== undefined) {
      return {
        brandState: "playing",
        brandReason:
          playLease !== undefined
            ? tr("{0} 正在播放", formatDriveBadge(playLease.drive))
            : tr("mpv 正在播放"),
      };
    }

    return { brandState: "idle", brandReason: tr("空闲待命") };
  }, [uiLanguage(),
    ackedErrorAt,
    activeProbes,
    activeRips,
    backupLast,
    bdJobs.byScope,
    cdJobs.byDrive,
    isBackupRunning,
    leases,
    localProbeCount,
    playerRunning,
  ]);

  const acknowledgeBrandError = useCallback(() => {
    setAckedErrorAt(Date.now());
  }, []);

  const cancelRipItem = useCallback(
    async (item: GlobalActiveRipItem) => {
      setCancellingJobs((prev) => new Set(prev).add(item.jobId));
      try {
        if (item.kind === "bdRip") {
          await makemkvRipCancel(item.jobId, item.drive);
        } else if (item.kind === "cdRip") {
          await cdRipCancel(item.jobId, item.drive);
        } else {
          await makemkvBackupCancel(item.jobId);
        }
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("已请求取消任务"),
          message: tr("{0} {1}正在安全停止（其它光驱不受影响）", item.driveBadge, item.kindLabel),
        });
      } catch (error) {
        toast.pushError(tr("取消任务失败"), error, undefined, "user");
      } finally {
        if (mountedRef.current) {
          setCancellingJobs((prev) => {
            const next = new Set(prev);
            next.delete(item.jobId);
            return next;
          });
        }
      }
    },
    [toast],
  );

  const cancelProbeById = useCallback(
    async (probeId: string) => {
      try {
        await discProbeCancel(probeId);
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("已取消探测"),
          message: tr("探测任务 {0} 已请求终止", probeId),
        });
      } catch (error) {
        toast.pushError(tr("取消读取失败"), error, undefined, "user");
      }
    },
    [toast],
  );

  const api = useMemo<GlobalTaskMonitorApi>(
    () => ({
      activeRips,
      activeProbes,
      leases,
      leasesLoaded,
      leasesByDrive,
      refreshLeases,
      brandState,
      brandReason,
      acknowledgeBrandError,
      noteBdRipJob: dispatchBdJobs,
      beginLocalProbe,
      cancelRipItem,
      cancelProbeById,
    }),
    [
      acknowledgeBrandError,
      activeProbes,
      activeRips,
      beginLocalProbe,
      brandReason,
      brandState,
      cancelProbeById,
      cancelRipItem,
      leases,
      leasesLoaded,
      leasesByDrive,
      refreshLeases,
    ],
  );

  return (
    <GlobalTaskMonitorContext.Provider value={api}>
      {children}
    </GlobalTaskMonitorContext.Provider>
  );
}
