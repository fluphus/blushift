import { discProbeReducer } from "./discProbeState.ts";
import type { DiscProbeAction, DiscProbeStateByScope } from "./discProbeState.ts";
import {
  bdRipJobsReducer,
  bdRipScopeKeyForEvent,
  cdRipJobsReducer,
  cdRipScopeKeyForEvent,
  emptyBdRipJob,
  emptyCdRipJob,
  isCdRipJobRunning,
} from "./parallelRipJobs.ts";
import type {
  BdRipJobsAction,
  BdRipJobsState,
  CdRipJobsAction,
  CdRipJobsState,
} from "./parallelRipJobs.ts";
import type {
  BdRipJobStatusDto,
  CdJobStatusDto,
  DiscProbeStatusDto,
  MakemkvBackupJobStatusDto,
} from "./types.ts";

interface WebUiTaskSnapshot {
  status: {
    makemkvRip: BdRipJobStatusDto;
    cdJob: CdJobStatusDto;
    backup: MakemkvBackupJobStatusDto;
    discProbe: DiscProbeStatusDto;
  };
  requestedAt: number;
}

export function subscribeWebUiTaskSnapshot(listener: (snapshot: WebUiTaskSnapshot) => void): () => void {
  if (typeof window === "undefined" ||
      !(globalThis as { __BLUSHIFT_WEBUI__?: boolean }).__BLUSHIFT_WEBUI__) {
    return () => undefined;
  }
  const name = "blushift:webui-task-snapshot";
  const onSnapshot = (event: Event) => listener((event as CustomEvent<WebUiTaskSnapshot>).detail);
  window.addEventListener(name, onSnapshot);
  return () => window.removeEventListener(name, onSnapshot);
}

type SnapshotAction<T> = { type: "webUiSnapshot"; status: T; requestedAt: number };
export type BdRipSnapshotAction = BdRipJobsAction | SnapshotAction<BdRipJobStatusDto>;
export type CdRipSnapshotAction = CdRipJobsAction | SnapshotAction<CdJobStatusDto>;

export function bdRipSnapshotReducer(state: BdRipJobsState, action: BdRipSnapshotAction): BdRipJobsState {
  if (action.type !== "webUiSnapshot") return bdRipJobsReducer(state, action);

  const { status, requestedAt } = action;
  const activeByScope = new Map(status.active.map((item) => [bdRipScopeKeyForEvent(state, item), item.jobId]));
  const byScope = { ...state.byScope };
  for (const [key, job] of Object.entries(byScope)) {
    if (job.updatedAt > requestedAt) continue;
    const activeId = activeByScope.get(key);
    if (activeId !== undefined) {
      // 新快照的进度取代断流前的进度事件。
      byScope[key] = {
        ...job,
        progress: null,
        terminal: null,
        cancelBusy: job.jobId === activeId && job.cancelBusy,
      };
    } else if (job.jobId !== null && job.terminal === null) {
      byScope[key] = {
        ...emptyBdRipJob(key, job.drive),
        last: job.last,
        startBusy: job.startBusy,
        startError: job.startError,
        updatedAt: requestedAt,
      };
    }
  }
  const canApply = (item: { jobId: string; drive: string | null }) =>
    (state.byScope[bdRipScopeKeyForEvent(state, item)]?.updatedAt ?? 0) <= requestedAt;
  return bdRipJobsReducer({ ...state, byScope }, {
    type: "sync",
    active: status.active.filter(canApply),
    last: status.last.filter(canApply),
    now: requestedAt,
  });
}

export function cdRipSnapshotReducer(state: CdRipJobsState, action: CdRipSnapshotAction): CdRipJobsState {
  if (action.type !== "webUiSnapshot") return cdRipJobsReducer(state, action);

  const { status, requestedAt } = action;
  const canApply = (item: { jobId: string; drive: string }) =>
    (state.byDrive[cdRipScopeKeyForEvent(state, item)]?.updatedAt ?? 0) <= requestedAt;
  const active = status.active.filter(canApply);
  const byDrive = { ...state.byDrive };
  const jobDrive = { ...state.jobDrive };
  for (const item of active) {
    const key = cdRipScopeKeyForEvent(state, item);
    const job = byDrive[key];
    if (job?.jobId === item.jobId) {
      byDrive[key] = { ...job, progress: null, terminal: null };
    } else if (job !== undefined) {
      // 后端活动任务可替换该盘上任何断流前保留的任务。
      byDrive[key] = {
        ...emptyCdRipJob(job.drive),
        startBusy: job.startBusy,
        startError: job.startError,
        localRevision: job.localRevision,
      };
      delete jobDrive[item.jobId];
    }
  }
  const synced = cdRipJobsReducer({ ...state, byDrive, jobDrive }, {
    type: "sync",
    active,
    last: status.last.filter(canApply),
    now: requestedAt,
  });
  const activeIds = new Set(status.active.map((item) => item.jobId));
  const reconciled = { ...synced.byDrive };
  for (const [key, job] of Object.entries(reconciled)) {
    if (!isCdRipJobRunning(job) || job.updatedAt > requestedAt || activeIds.has(job.jobId)) continue;
    reconciled[key] = {
      ...emptyCdRipJob(job.drive),
      last: job.last,
      startBusy: job.startBusy,
      startError: job.startError,
      localRevision: job.localRevision,
      updatedAt: requestedAt,
    };
  }
  return { ...synced, byDrive: reconciled };
}

type ProbeSnapshot = Extract<DiscProbeAction, { type: "sync" }>["probes"];
export type DiscProbeSnapshotAction = DiscProbeAction | SnapshotAction<ProbeSnapshot>;

export function discProbeSnapshotReducer(
  state: DiscProbeStateByScope,
  action: DiscProbeSnapshotAction,
): DiscProbeStateByScope {
  if (action.type !== "webUiSnapshot") return discProbeReducer(state, action);

  const { status, requestedAt } = action;
  const activeIds = new Set(status.map(({ probe }) => probe.probeId));
  const next = { ...state };
  for (const [key, scope] of Object.entries(state)) {
    if (scope.probeId === null || activeIds.has(scope.probeId) ||
        (scope.lastEventAt ?? scope.startedAt ?? 0) > requestedAt) continue;
    next[key] = {
      ...scope,
      status: "idle",
      probeId: null,
      lastProbeId: scope.probeId,
      phase: null,
      message: null,
      hk: null,
      startedAt: null,
    };
  }
  return discProbeReducer(next, {
    type: "sync",
    probes: status.filter(({ key }) =>
      (state[key]?.lastEventAt ?? state[key]?.startedAt ?? 0) <= requestedAt),
    now: requestedAt,
  });
}
