/**
 * R125：BD/DVD 抓取 + CD 抓取「按光驱多槽位并行」前端纯状态层。
 *
 * 目标：
 * - **按 drive/jobId 维护每个盘的抓取任务状态/进度/错误/结果**：切换盘只切换展示作用域，
 *   不丢另一盘正在跑的任务；另一盘在跑时仍可启动当前盘；
 * - 事件按 `jobId` + `drive` 路由（后端 R125 在 payload 里新增 `drive`）：迟到/异盘事件
 *   只更新对应盘槽位，**绝不覆盖**当前盘或另一盘；
 * - 取消/开始按钮只看**当前盘**任务（跨盘并行不互相禁用）；
 * - 结果 `last` 按盘保存（后端返回数组）。
 *
 * 本模块**无 React/无 IPC/无运行时依赖**（可用 `node app/src/lib/parallelRipJobs.test.ts`
 * 直接跑单测）；面板用 `useReducer` + 选择器消费。
 */

import { normalizeDriveId } from "./format.ts";
import { parseRipStartedAtMs } from "./ripRate.ts";
import type { RipMediaKind, RipTitleSizes } from "./ripRate.ts";
import type {
  BdRipActiveDto,
  BdRipEventDto,
  BdRipLastJobDto,
  BdRipPhase,
  CdActiveJobDto,
  CdLastJobDto,
  CdPhase,
  CdProgressEventDto,
} from "./types.ts";

/* ─── 作用域键 ─────────────────────────────────────────────────────────── */

/** 无法映射光驱的 BD 抓取（ISO/目录来源且尚未绑定盘符）使用的全局保守作用域键。 */
export const BD_RIP_UNKNOWN_SCOPE = "@bdrip:unknown";

/**
 * 光驱标识规范化（跨平台；非法返回 null）。
 *
 * - Windows：`"f"` / `"F:"` / `"F:\\"` → `"F"`；
 * - Linux：`"sr0"` / `"SR0"` / `"/dev/sr0"` → `"sr0"`（0–35）。
 *
 * 名称保留 `normalizeDriveLetter` 仅为向后兼容；实现统一走 `format.ts`。
 */
export function normalizeDriveLetter(drive: string | null | undefined): string | null {
  return normalizeDriveId(drive);
}

/** 物理盘作用域键（与 R124 标题探测的 `disc:F` 命名一致）。 */
export function bdRipDriveScopeKey(drive: string | null | undefined): string | null {
  const letter = normalizeDriveLetter(drive);
  return letter === null ? null : `disc:${letter}`;
}

/** CD 抓取作用域键（CD 抓取始终有物理盘）。 */
export function cdRipDriveScopeKey(drive: string | null | undefined): string {
  return `cd:${normalizeDriveLetter(drive) ?? "?"}`;
}

/** BD 终态阶段。 */
export function isBdRipTerminalPhase(phase: BdRipPhase | string): boolean {
  return phase === "done" || phase === "partial" || phase === "error" || phase === "cancelled";
}

/** CD 终态阶段。 */
export function isCdRipTerminalPhase(phase: CdPhase | string): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

/* ─── BD/DVD 抓取多槽位 reducer ─────────────────────────────────────────── */

/** 两个视图共用启动回执及启动时的标题选择，避免用当前打开的盘推算其它任务。 */
export interface BdRipStartAction {
  type: "started";
  key: string;
  drive: string | null;
  jobId: string;
  now: number;
  rate?: RipTitleSizes & { mediaKind: RipMediaKind; startedAtMs: number | null };
}

/** 单个盘的 BD/DVD 抓取视图（面板直接渲染）。 */
export interface BdRipJobScope {
  /** 作用域键（`disc:F` / `iso:<path>` / `@bdrip:unknown`）。 */
  key: string;
  /** 物理盘符（ISO/目录来源为 null）。 */
  drive: string | null;
  /** 当前任务 id（null = 该盘空闲）。 */
  jobId: string | null;
  /** 仅本次抓取的测速依据，外部启动的任务可能只有百分比。 */
  rate?: BdRipStartAction["rate"];
  /** 阶段（无任务为 null）。 */
  phase: BdRipPhase | null;
  /** 百分比 0..=100。 */
  percent: number;
  /** 阶段说明。 */
  message: string;
  /** 最近一条实时事件（终态后仍保留，供结果卡展示）。 */
  progress: BdRipEventDto | null;
  /** 该 job 的终态事件（null = 未结束/未知）。 */
  terminal: BdRipEventDto | null;
  /** 页面重挂时的 `active` 快照（无实时事件时兜底）。 */
  active: BdRipActiveDto | null;
  /** 该盘最近一次终态结果。 */
  last: BdRipLastJobDto | null;
  /** 启动中（按盘；另一盘启动不影响本盘）。 */
  startBusy: boolean;
  /** 启动错误（按盘；切盘后仍保留，便于回到该盘查看）。 */
  startError: string | null;
  /** 取消请求中。 */
  cancelBusy: boolean;
  /** 最后更新时间（epoch ms，诊断/测试用）。 */
  updatedAt: number;
}

/** BD/DVD 多槽位状态。 */
export interface BdRipJobsState {
  /** 作用域键 → 盘内任务视图（只保留出现过的盘）。 */
  byScope: Record<string, BdRipJobScope>;
  /** jobId → 作用域键（实时事件按 jobId 路由到正确盘）。 */
  jobScope: Record<string, string>;
}

export const EMPTY_BD_RIP_JOBS: BdRipJobsState = { byScope: {}, jobScope: {} };

/** 构造空盘视图。 */
export function emptyBdRipJob(key: string, drive: string | null = null): BdRipJobScope {
  return {
    key,
    drive: normalizeDriveLetter(drive),
    jobId: null,
    phase: null,
    percent: 0,
    message: "",
    progress: null,
    terminal: null,
    active: null,
    last: null,
    startBusy: false,
    startError: null,
    cancelBusy: false,
    updatedAt: 0,
  };
}

/** 读取某作用域视图（不存在时返回空视图，不写入 state）。 */
export function getBdRipJob(state: BdRipJobsState, key: string): BdRipJobScope {
  return state.byScope[key] ?? emptyBdRipJob(key);
}

/** 读取某盘视图（无记录时返回空视图）。 */
export function getBdRipJobForDrive(
  state: BdRipJobsState,
  drive: string | null | undefined,
): BdRipJobScope | null {
  const key = bdRipDriveScopeKey(drive);
  return key === null ? null : (state.byScope[key] ?? null);
}

/** 是否**任意**盘有活动任务（跨盘并行时用于展示全局提示，不用于禁用当前盘按钮）。 */
export function bdRipActiveScopes(state: BdRipJobsState): BdRipJobScope[] {
  return Object.values(state.byScope)
    .filter((job) => job.jobId !== null && job.terminal === null)
    .sort((left, right) => left.key.localeCompare(right.key));
}

/** 事件应归属的作用域键：优先 `drive`，其次 jobId 已知映射，最后未知盘全局槽。 */
export function bdRipScopeKeyForEvent(
  state: BdRipJobsState,
  event: Pick<BdRipEventDto, "jobId" | "drive">,
): string {
  const driveKey = bdRipDriveScopeKey(event.drive ?? null);
  if (driveKey !== null) return driveKey;
  return state.jobScope[event.jobId] ?? BD_RIP_UNKNOWN_SCOPE;
}

/** BD/DVD 多槽位 action。 */
export type BdRipJobsAction =
  | { type: "startRequest"; key: string; drive: string | null; now: number }
  | BdRipStartAction
  | { type: "startFailed"; key: string; error: string; now: number }
  | { type: "event"; event: BdRipEventDto; now: number }
  | {
      type: "sync";
      active: readonly BdRipActiveDto[];
      last: readonly BdRipLastJobDto[];
      now: number;
    }
  | { type: "syncActive"; active: BdRipActiveDto; now: number }
  | { type: "syncLast"; last: BdRipLastJobDto; now: number }
  | { type: "cancelBusy"; key: string; busy: boolean }
  | { type: "eject"; key: string; now: number }
  | { type: "clear"; key: string; now: number }
  | { type: "clearError"; key: string };

function patchBdScope(
  state: BdRipJobsState,
  key: string,
  drive: string | null,
  patch: (job: BdRipJobScope) => BdRipJobScope,
): BdRipJobsState {
  const current = state.byScope[key] ?? emptyBdRipJob(key, drive);
  const next = patch({ ...current, drive: current.drive ?? normalizeDriveLetter(drive) });
  return { ...state, byScope: { ...state.byScope, [key]: next } };
}

// 极快任务可能先出现在 last，或者进度事件丢失。只结束完全相同的任务，
// 保留真实终态事件和同一光驱上已经启动的下一份任务。
function finishBdJob(job: BdRipJobScope, last: BdRipLastJobDto, now: number): BdRipJobScope {
  const drive = normalizeDriveLetter(last.drive) ?? job.drive;
  const finished = job.jobId === last.jobId && !job.terminal;
  return {
    ...(finished ? emptyBdRipJob(job.key, drive) : job),
    drive, last, updatedAt: now, startBusy: job.startBusy, startError: job.startError,
  };
}

// 同一份任务的本地标题大小和实时事件可以沿用。换任务时不保留旧进度、速度或取消锁。
function applyBdActive(job: BdRipJobScope, active: BdRipActiveDto, now: number): BdRipJobScope {
  if (job.terminal?.jobId === active.jobId || job.last?.jobId === active.jobId) return job;
  if (job.updatedAt > now && job.jobId !== active.jobId) return job;
  const same = job.jobId === active.jobId;
  return {
    ...job,
    drive: normalizeDriveLetter(active.drive) ?? job.drive,
    jobId: active.jobId,
    rate: same ? job.rate : undefined,
    progress: same ? job.progress : null,
    cancelBusy: same && job.cancelBusy,
    phase: active.phase,
    percent: active.percent,
    message: active.message,
    active,
    terminal: null,
    updatedAt: Math.max(now, job.updatedAt),
  };
}

/** BD/DVD 抓取多槽位 reducer（纯函数）。 */
export function bdRipJobsReducer(
  state: BdRipJobsState,
  action: BdRipJobsAction,
): BdRipJobsState {
  switch (action.type) {
    case "startRequest":
      return patchBdScope(state, action.key, action.drive, (job) => ({
        ...job,
        startBusy: true,
        startError: null,
        updatedAt: action.now,
      }));
    case "started": {
      // 进度、终态或 last 都可能早于启动回执。ISO 在回执前没有盘符，须同时转移临时槽。
      const previousKey = state.jobScope[action.jobId];
      const previous = state.byScope[previousKey];
      const byScope = { ...state.byScope };
      if (previousKey === BD_RIP_UNKNOWN_SCOPE && action.key !== previousKey &&
          (previous?.jobId === action.jobId || previous?.last?.jobId === action.jobId)) {
        byScope[action.key] = { ...previous, key: action.key };
        delete byScope[previousKey];
      }
      const current = byScope[action.key];
      if (current?.last?.jobId === action.jobId && current.jobId !== action.jobId) {
        byScope[action.key] = { ...current, startBusy: false };
      } else {
        const job = current?.jobId === action.jobId ? current : {
          ...emptyBdRipJob(action.key, action.drive), jobId: action.jobId, phase: "starting" as const,
        };
        byScope[action.key] = {
          ...job, rate: action.rate, startBusy: false, startError: null, updatedAt: action.now,
        };
      }
      return { byScope, jobScope: { ...state.jobScope, [action.jobId]: action.key } };
    }
    case "startFailed":
      return patchBdScope(state, action.key, null, (job) => ({
        ...job,
        startBusy: false,
        startError: action.error,
        updatedAt: action.now,
      }));
    case "cancelBusy":
      return patchBdScope(state, action.key, null, (job) => ({
        ...job,
        cancelBusy: action.busy,
      }));
    case "clearError":
      return patchBdScope(state, action.key, null, (job) => ({
        ...job,
        startError: null,
      }));
    case "event": {
      const key = bdRipScopeKeyForEvent(state, action.event);
      const event = action.event;
      const terminal = isBdRipTerminalPhase(event.phase);
      const current = state.byScope[key];
      if (current?.last?.jobId === event.jobId && (!terminal || (current.jobId && current.jobId !== event.jobId))) return state;
      if (current?.terminal?.jobId === event.jobId && !terminal) return state;
      if (current?.jobId && current.jobId !== event.jobId && state.jobScope[event.jobId]) return state;
      const withEvent = patchBdScope(state, key, event.drive ?? null, (job) => ({
        ...job,
        drive: normalizeDriveLetter(event.drive ?? null) ?? job.drive,
        jobId: event.jobId,
        phase: event.phase,
        percent: event.percent,
        message: event.message,
        progress: event,
        rate: job.jobId === event.jobId ? job.rate : undefined,
        terminal: terminal ? event : null,
        active: !terminal && job.jobId === event.jobId ? job.active : null,
        cancelBusy: !terminal && job.jobId === event.jobId && job.cancelBusy,
        updatedAt: action.now,
      }));
      return {
        ...withEvent,
        jobScope: { ...withEvent.jobScope, [event.jobId]: key },
      };
    }
    case "sync": {
      let next: BdRipJobsState = { byScope: { ...state.byScope }, jobScope: { ...state.jobScope } };
      for (const active of action.active) {
        const key =
          bdRipDriveScopeKey(active.drive) ??
          next.jobScope[active.jobId] ??
          BD_RIP_UNKNOWN_SCOPE;
        next = patchBdScope(next, key, active.drive, (job) => applyBdActive(job, active, action.now));
        next = {
          ...next,
          jobScope: { ...next.jobScope, [active.jobId]: key },
        };
      }
      for (const last of action.last) {
        const key =
          bdRipDriveScopeKey(last.drive) ?? next.jobScope[last.jobId] ?? BD_RIP_UNKNOWN_SCOPE;
        next = patchBdScope(next, key, last.drive, (job) => finishBdJob(job, last, action.now));
        next = {
          ...next,
          jobScope: { ...next.jobScope, [last.jobId]: key },
        };
      }
      return next;
    }
    case "syncActive": {
      const active = action.active;
      const key =
        bdRipDriveScopeKey(active.drive) ??
        state.jobScope[active.jobId] ??
        BD_RIP_UNKNOWN_SCOPE;
      const withActive = patchBdScope(state, key, active.drive, (job) => applyBdActive(job, active, action.now));
      return {
        ...withActive,
        jobScope: { ...withActive.jobScope, [active.jobId]: key },
      };
    }
    case "syncLast": {
      const last = action.last;
      const key =
        bdRipDriveScopeKey(last.drive) ??
        state.jobScope[last.jobId] ??
        BD_RIP_UNKNOWN_SCOPE;
      const withLast = patchBdScope(state, key, last.drive, (job) => finishBdJob(job, last, action.now));
      return {
        ...withLast,
        jobScope: { ...withLast.jobScope, [last.jobId]: key },
      };
    }
    case "clear":
      return patchBdScope(state, action.key, null, (job) => ({
        ...emptyBdRipJob(action.key, job.drive),
      }));
    case "eject": {
      const byScope = { ...state.byScope };
      delete byScope[action.key];
      const jobScope: Record<string, string> = {};
      for (const [jobId, scope] of Object.entries(state.jobScope)) {
        if (scope !== action.key) jobScope[jobId] = scope;
      }
      return { byScope, jobScope };
    }
    default:
      return state;
  }
}

/* ─── CD 抓取多槽位 reducer ─────────────────────────────────────────────── */

/** 单个盘的 CD 抓取视图（面板直接渲染）。 */
export interface CdRipJobScope {
  key: string;
  /** 物理盘符（大写；CD 抓取始终有盘）。 */
  drive: string;
  /** 展示中的任务，结束后仍保留同一 ID。 */
  jobId: string | null;
  clearedJobId: string | null;
  startedAtMs: number | null;
  phase: CdPhase | null;
  percent: number;
  message: string;
  progress: CdProgressEventDto | null;
  terminal: Pick<CdProgressEventDto, "jobId" | "phase" | "at"> | null;
  /** 失败和取消事件可能将百分比清零。仅保留同一任务最后一次真实的工作阶段。 */
  stoppedAt?: { phase: CdPhase; percent: number };
  active: CdActiveJobDto | null;
  last: CdLastJobDto | null;
  startBusy: boolean;
  startError: string | null;
  cancelBusy: boolean;
  /** 本地任务动作和实时事件的版本，用于拒绝较早发起的状态查询。 */
  localRevision: number;
  updatedAt: number;
}

/** CD 抓取多槽位状态。 */
export interface CdRipJobsState {
  byDrive: Record<string, CdRipJobScope>;
  /** 已见过的 jobId → 盘作用域键，也用于识别迟到的旧任务事件。 */
  jobDrive: Record<string, string>;
  lastSyncId: number;
}

export const EMPTY_CD_RIP_JOBS: CdRipJobsState = { byDrive: {}, jobDrive: {}, lastSyncId: 0 };

export function emptyCdRipJob(drive: string): CdRipJobScope {
  const letter = normalizeDriveLetter(drive) ?? "?";
  return {
    key: cdRipDriveScopeKey(letter),
    drive: letter,
    jobId: null,
    clearedJobId: null,
    startedAtMs: null,
    phase: null,
    percent: 0,
    message: "",
    progress: null,
    terminal: null,
    active: null,
    last: null,
    startBusy: false,
    startError: null,
    cancelBusy: false,
    localRevision: 0,
    updatedAt: 0,
  };
}

export function getCdRipJob(state: CdRipJobsState, drive: string): CdRipJobScope {
  const key = cdRipDriveScopeKey(drive);
  return state.byDrive[key] ?? emptyCdRipJob(drive);
}

export function isCdRipJobRunning(
  job: CdRipJobScope,
): job is CdRipJobScope & { jobId: string; terminal: null } {
  return job.jobId !== null && job.terminal === null;
}

export function canStartCdRipJob(job: CdRipJobScope): boolean {
  return !job.startBusy && !isCdRipJobRunning(job);
}

/** CD 事件归属的盘：`drive` → jobId 映射 → 未知盘键（不会误覆盖其它盘）。 */
export function cdRipScopeKeyForEvent(
  state: CdRipJobsState,
  event: Pick<CdProgressEventDto, "jobId" | "drive">,
): string {
  const drive = normalizeDriveLetter(event.drive);
  if (drive !== null) return cdRipDriveScopeKey(drive);
  return state.jobDrive[event.jobId] ?? cdRipDriveScopeKey(null);
}

/** CD 多槽位 action。 */
export type CdRipJobsAction =
  | { type: "startRequest"; drive: string; now: number }
  | { type: "started"; drive: string; jobId: string; startedAt?: string; now: number }
  | { type: "startFailed"; drive: string; error: string | null; now: number }
  | { type: "event"; event: CdProgressEventDto; now: number }
  | {
      type: "sync";
      active: readonly CdActiveJobDto[];
      last: readonly CdLastJobDto[];
      now: number;
      request?: { id: number; byDrive: CdRipJobsState["byDrive"] };
    }
  | { type: "syncActive"; active: CdActiveJobDto; now: number }
  | { type: "syncLast"; last: CdLastJobDto; now: number }
  | { type: "cancelBusy"; drive: string; jobId: string; busy: boolean }
  | { type: "eject"; drive: string; now: number }
  | { type: "clear"; drive: string; now: number }
  | { type: "clearError"; drive: string };

function patchCdScope(
  state: CdRipJobsState,
  key: string,
  drive: string,
  patch: (job: CdRipJobScope) => CdRipJobScope,
  local = false,
): CdRipJobsState {
  const current = state.byDrive[key] ?? emptyCdRipJob(drive);
  const updated = patch(current);
  if (updated === current) return state;
  const next = local ? { ...updated, localRevision: current.localRevision + 1 } : updated;
  let jobDrive = state.jobDrive;
  for (const jobId of [next.jobId, next.last?.jobId]) {
    if (jobId != null && jobDrive[jobId] !== key) jobDrive = { ...jobDrive, [jobId]: key };
  }
  return { ...state, byDrive: { ...state.byDrive, [key]: next }, jobDrive };
}

/** CD 任务号由毫秒时间戳和进程内序号组成，WebUI 服务重启后序号会重置。 */
function compareCdJobIds(left: string, right: string): number | null {
  const pattern = /^cd-(\d+)-(\d+)$/;
  const a = pattern.exec(left);
  const b = pattern.exec(right);
  if (a === null || b === null) return null;
  return Number(a[1]) - Number(b[1]) || Number(a[2]) - Number(b[2]);
}

function canAdoptCdJob(
  state: CdRipJobsState,
  job: CdRipJobScope,
  jobId: string,
  allowUnordered: boolean,
): boolean {
  if (jobId === job.jobId) return true;
  if (state.jobDrive[jobId] !== undefined) return false;
  const latestJobId = job.jobId ?? job.clearedJobId;
  if (latestJobId === null) return true;
  const order = compareCdJobIds(jobId, latestJobId);
  return order === null ? (job.jobId === null || allowUnordered) : order > 0;
}

function beginCdJob(job: CdRipJobScope, jobId: string): CdRipJobScope {
  if (job.jobId === jobId) return job;
  return {
    ...emptyCdRipJob(job.drive),
    jobId,
    startBusy: job.startBusy,
    localRevision: job.localRevision,
  };
}

function stoppedAt(job: CdRipJobScope, phase: CdPhase) {
  if (phase !== "cancelled" && phase !== "error") return undefined;
  return job.phase && !isCdRipTerminalPhase(job.phase)
    ? { phase: job.phase, percent: job.percent }
    : job.stoppedAt;
}

function syncCdJobs(
  state: CdRipJobsState,
  { active, last, now, request }: Extract<CdRipJobsAction, { type: "sync" }>,
): CdRipJobsState {
  if (request !== undefined && request.id <= state.lastSyncId) return state;
  const changedSinceRequest = (key: string) =>
    request !== undefined &&
    (request.byDrive[key]?.localRevision ?? 0) !== (state.byDrive[key]?.localRevision ?? 0);

  let next = request === undefined ? state : { ...state, lastSyncId: request.id };
  const activeByDrive = new Map<string, string>();
  for (const item of active) {
    const key = cdRipScopeKeyForEvent(next, item);
    const changed = changedSinceRequest(key);
    activeByDrive.set(key, item.jobId);
    next = patchCdScope(next, key, item.drive, (job) => {
      const sameJob = job.jobId === item.jobId;
      if (!sameJob && (changed || !canAdoptCdJob(next, job, item.jobId, request !== undefined))) {
        return job;
      }
      const base = beginCdJob(job, item.jobId);
      const startedAtMs = parseRipStartedAtMs(item.startedAt) ?? base.startedAtMs;
      // 同一任务的开始时间可以补齐。已知终态或请求发出后的实时进度优先。
      if (base.terminal !== null || changed || (request === undefined && base.progress !== null)) {
        return startedAtMs === base.startedAtMs ? job : { ...base, startedAtMs };
      }
      return {
        ...base,
        startedAtMs,
        phase: item.phase,
        percent: item.percent,
        message: item.message,
        progress: null,
        stoppedAt: undefined,
        active: item,
        updatedAt: now,
      };
    });
  }
  for (const item of last) {
    const key = cdRipScopeKeyForEvent(next, item);
    const activeId = activeByDrive.get(key);
    next = patchCdScope(next, key, item.drive, (job) => {
      const sameJob = job.jobId === item.jobId;
      const knownKey = next.jobDrive[item.jobId];
      if (knownKey !== undefined && knownKey !== key) return job;
      if (!sameJob && changedSinceRequest(key)) return job;

      if (activeId !== undefined) {
        // 快照可同时携带当前活动任务与其上一条结果。
        if (isCdRipJobRunning(job) && job.jobId === activeId && !sameJob && job.last === null) {
          return { ...job, last: item, updatedAt: now };
        }
        return job;
      }

      const startedAtMs = parseRipStartedAtMs(item.startedAt);
      const hasNewerStart = startedAtMs !== null && job.startedAtMs !== null &&
        startedAtMs > job.startedAtMs;
      if (!canAdoptCdJob(next, job, item.jobId, hasNewerStart)) return job;
      const base = beginCdJob(job, item.jobId);
      const phase = item.ok ? "done" : item.error?.code === "CD_CANCELLED" ? "cancelled" : "error";
      return {
        ...base,
        ...(base.terminal === null && {
          phase,
          percent: item.ok ? 100 : 0,
          message: item.error?.message ?? "",
          progress: null,
          terminal: { jobId: item.jobId, phase, at: item.finishedAt },
          stoppedAt: stoppedAt(base, phase),
        }),
        startedAtMs: startedAtMs ?? base.startedAtMs,
        active: null,
        last: item,
        cancelBusy: false,
        updatedAt: now,
      };
    });
  }
  return next;
}

/** CD 抓取多槽位 reducer（纯函数）。 */
export function cdRipJobsReducer(
  state: CdRipJobsState,
  action: CdRipJobsAction,
): CdRipJobsState {
  switch (action.type) {
    case "startRequest": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) => canStartCdRipJob(job) ? ({
        ...job,
        startBusy: true,
        startError: null,
        updatedAt: action.now,
      }) : job, true);
    }
    case "started": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) => {
        if (!canAdoptCdJob(state, job, action.jobId, !isCdRipJobRunning(job))) {
          return job.startBusy ? { ...job, startBusy: false } : job;
        }
        const base = beginCdJob(job, action.jobId);
        return {
          ...base,
          phase: base.phase ?? "probing",
          startedAtMs: parseRipStartedAtMs(action.startedAt) ?? base.startedAtMs,
          startBusy: false,
          startError: null,
          updatedAt: action.now,
        };
      }, true);
    }
    case "startFailed": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) => job.startBusy ? ({
        ...job,
        startBusy: false,
        startError: action.error,
        updatedAt: action.now,
      }) : job);
    }
    case "cancelBusy": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) =>
        isCdRipJobRunning(job) && job.jobId === action.jobId && job.cancelBusy !== action.busy
          ? { ...job, cancelBusy: action.busy }
          : job,
      );
    }
    case "clearError": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) => ({ ...job, startError: null }));
    }
    case "event": {
      const event = action.event;
      const key = cdRipScopeKeyForEvent(state, event);
      const terminal = isCdRipTerminalPhase(event.phase);
      return patchCdScope(state, key, event.drive, (job) => {
        if (!canAdoptCdJob(state, job, event.jobId, !isCdRipJobRunning(job))) return job;
        const base = beginCdJob(job, event.jobId);
        if (base.terminal !== null && (!terminal || base.progress !== null)) return job;
        return {
          ...base,
          phase: event.phase,
          percent: event.percent,
          message: event.message,
          progress: event,
          terminal: terminal ? event : null,
          stoppedAt: stoppedAt(base, event.phase),
          active: terminal ? null : base.active,
          cancelBusy: terminal ? false : base.cancelBusy,
          updatedAt: action.now,
        };
      }, true);
    }
    case "sync":
      return syncCdJobs(state, action);
    case "syncActive":
      return syncCdJobs(state, { type: "sync", active: [action.active], last: [], now: action.now });
    case "syncLast":
      return syncCdJobs(state, { type: "sync", active: [], last: [action.last], now: action.now });
    case "clear": {
      const key = cdRipDriveScopeKey(action.drive);
      return patchCdScope(state, key, action.drive, (job) =>
        canStartCdRipJob(job)
          ? { ...emptyCdRipJob(job.drive), clearedJobId: job.jobId ?? job.clearedJobId }
          : job,
      true);
    }
    case "eject": {
      const key = cdRipDriveScopeKey(action.drive);
      const byDrive = { ...state.byDrive };
      delete byDrive[key];
      const jobDrive: Record<string, string> = {};
      for (const [jobId, scope] of Object.entries(state.jobDrive)) {
        if (scope !== key) jobDrive[jobId] = scope;
      }
      return { ...state, byDrive, jobDrive };
    }
    default:
      return state;
  }
}
