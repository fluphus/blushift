/**
 * R124：标题探测「按光驱多槽位并行」的前端状态（纯 reducer，无 React/IPC 依赖）。
 *
 * 背景：R61–R123 的后端标题探测是**全局单槽位**，前端也只有一份 `titles/titlesBusy/...`；
 * R124 起后端按光驱并行（不同盘可同时探测），前端必须按「来源作用域」隔离状态：
 * - 每个光驱（`disc:F`）各自保存：探测进度/阶段/已探测结果/选择/错误/探测时间；
 * - 切换光驱只切换展示的作用域，**不丢**另一个盘的探测进度/标题/选择；
 * - 探测事件按 `probeId` + `drive` 路由到对应作用域（ISO/目录来源无法映射盘符时用作用域
 *   键 `iso:<path>` / `file:<path>` / `dev:<value>` 兜底）；
 * - 终端事件（done/error/cancelled）只影响对应 probe，不误清其它盘。
 *
 * 本模块是纯函数/纯 reducer：供 `DiscRipPanel` 使用，并被 `discProbeState.test.ts` 直接
 * `node` 运行验证（不访问光驱、不发 IPC）。
 */

import { tr } from "../i18n/text.ts";
import { normalizeDriveId } from "./format.ts";
import type {
  BdHkDownloadDto,
  DiscProbeEventDto,
  DiscProbePhase,
  DiscTitlesDto,
} from "./types.ts";

/** 来源作用域键：`disc:F` / `iso:<path>` / `file:<path>` / `dev:<value>`。 */
export type DiscProbeScopeKey = string;

/** 探测会话状态（`probing` 期间才有 `probeId`/计时）。 */
export type DiscProbeSessionStatus = "idle" | "probing" | "done" | "error" | "cancelled";

/** 单个来源作用域的标题探测/标题列表状态。 */
export interface DiscProbeScopeState {
  status: DiscProbeSessionStatus;
  /** 当前/最近一次探测 id（终态/空闲为 null）。 */
  probeId: string | null;
  /** R124：本作用域最近关联过的 probe id（用于丢弃上一轮探测的迟到事件）。 */
  lastProbeId: string | null;
  /** 最近事件阶段（进度卡片展示）。 */
  phase: DiscProbePhase | null;
  /** 最近事件说明文案。 */
  message: string | null;
  /** 最近事件附带的 HK 快照（HK 横幅依据）。 */
  hk: BdHkDownloadDto | null;
  /** 探测开始时间（epoch ms；「探测中… 已 N 秒」本地计时）。 */
  startedAt: number | null;
  /** 已探测到的标题列表（属于该作用域；切盘不丢）。 */
  titles: DiscTitlesDto | null;
  /** 当前作用域所勾选的标题 id。 */
  selected: ReadonlySet<number>;
  /** 探测失败错误（`[CODE] …`；取消不当作错误）。 */
  error: string | null;
  /** 非错误提示（取消/切盘/重挂等）。 */
  notice: string | null;
  /** 最近一次成功探测完成时间（epoch ms；null = 从未成功）。 */
  probedAt: number | null;
  /** 最近事件到达时间（epoch ms；用于同步/旧事件判断）。 */
  lastEventAt: number | null;
}

export type DiscProbeStateByScope = Record<DiscProbeScopeKey, DiscProbeScopeState>;

const EMPTY_SELECTION: ReadonlySet<number> = new Set<number>();

/** 空作用域（模块级常量：只读；reducer 永不原地修改）。 */
export const EMPTY_DISC_PROBE_SCOPE: DiscProbeScopeState = Object.freeze({
  status: "idle",
  probeId: null,
  lastProbeId: null,
  phase: null,
  message: null,
  hk: null,
  startedAt: null,
  titles: null,
  selected: EMPTY_SELECTION,
  error: null,
  notice: null,
  probedAt: null,
  lastEventAt: null,
});

/** 读取作用域状态（不存在 → 空状态常量）。 */
export function getDiscProbeScope(
  state: DiscProbeStateByScope,
  key: DiscProbeScopeKey,
): DiscProbeScopeState {
  return state[key] ?? EMPTY_DISC_PROBE_SCOPE;
}

/**
 * 规范化光驱标识（大小写/冒号/`/dev/` 前缀差异不影响作用域归属）。
 *
 * Windows `"f:"` → `"F"`；Linux `"/dev/sr0"` → `"sr0"`；非法 → `null`。
 * 名称保留 `normalizeDriveLetter` 仅为向后兼容；实现统一走 `format.ts`。
 */
export function normalizeDriveLetter(drive: string | null | undefined): string | null {
  return normalizeDriveId(drive);
}

/** 盘符 → 作用域键（非盘符 → null）。 */
export function driveScopeKey(drive: string | null | undefined): DiscProbeScopeKey | null {
  const letter = normalizeDriveLetter(drive);
  return letter === null ? null : `disc:${letter}`;
}

/**
 * 当前来源 → 作用域键。
 *
 * 光盘来源按盘符（大小写/冒号归一），iso/file/dev 按来源值（避免同一界面上不同来源串标题）。
 */
export function sourceScopeKey(input: {
  sourceKind: "disc" | "iso" | "file" | "dev";
  drive: string;
  sourceValue: string;
}): DiscProbeScopeKey {
  if (input.sourceKind === "disc") {
    const letter = normalizeDriveLetter(input.drive);
    return `disc:${letter ?? input.drive.trim()}`;
  }
  return `${input.sourceKind}:${input.sourceValue.trim()}`;
}

/** 作用域键 → 盘符（仅 `disc:X`；ISO/目录为 null）。 */
export function scopeKeyDrive(key: DiscProbeScopeKey): string | null {
  return key.startsWith("disc:") ? normalizeDriveLetter(key.slice(5)) : null;
}

/** `disc_probe_status.probes` 的单项（与后端 camelCase DTO 对齐）。 */
export interface DiscProbeStatusProbe {
  probeId: string;
  drive: string | null;
  elapsedMs: number;
  phase: DiscProbePhase;
  message: string;
}

export type DiscProbeAction =
  | { type: "start"; key: DiscProbeScopeKey; now: number }
  | { type: "event"; key: DiscProbeScopeKey; event: DiscProbeEventDto; now: number }
  | {
      type: "sync";
      probes: Array<{ key: DiscProbeScopeKey; probe: DiscProbeStatusProbe }>;
      now: number;
    }
  | {
      type: "success";
      key: DiscProbeScopeKey;
      titles: DiscTitlesDto;
      selected: ReadonlySet<number>;
      now: number;
    }
  | { type: "failure"; key: DiscProbeScopeKey; error: string }
  | { type: "cancelled"; key: DiscProbeScopeKey; notice: string }
  | { type: "select"; key: DiscProbeScopeKey; selected: ReadonlySet<number> }
  | { type: "clearTitles"; key: DiscProbeScopeKey; error: string | null }
  | { type: "clearError"; key: DiscProbeScopeKey }
  | { type: "clearNotice"; key: DiscProbeScopeKey }
  | { type: "eject"; key: DiscProbeScopeKey };

/** 探测终态（与后端 `done/error/cancelled` 对齐）。 */
export function isProbeTerminalPhase(phase: DiscProbePhase | string): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

/** 浅更新某个作用域（不修改原 state）。 */
function patchScope(
  state: DiscProbeStateByScope,
  key: DiscProbeScopeKey,
  patch: Partial<DiscProbeScopeState>,
): DiscProbeStateByScope {
  return { ...state, [key]: { ...getDiscProbeScope(state, key), ...patch } };
}

/**
 * 探测事件 → 作用域键（R124：按 `probeId` + `drive` 路由）。
 *
 * 优先级：
 * 1. 已绑定 `probeId → key`（同一次探测的后续事件必须回到同一作用域）；
 * 2. 事件带盘符 → `disc:<盘符>`；
 * 3. 事件无盘符（ISO/目录/自动选盘尚未解析）→ 最近一次开始、且尚未绑定 probeId 的作用域；
 * 4. 兜底当前作用域（保证事件不丢，但不会误改其它已绑定作用域）。
 *
 * 纯函数：`probeIdToKey` 由调用方在事件带盘符时先行写入。
 */
export function routeProbeEventKey(
  event: Pick<DiscProbeEventDto, "probeId" | "drive">,
  bindings: {
    probeIdToKey: ReadonlyMap<string, DiscProbeScopeKey>;
    fallbackKey: DiscProbeScopeKey;
    pendingKey: DiscProbeScopeKey | null;
  },
): DiscProbeScopeKey | null {
  const bound = bindings.probeIdToKey.get(event.probeId);
  if (bound !== undefined) return bound;
  const byDrive = driveScopeKey(event.drive);
  if (byDrive !== null) return byDrive;
  if (bindings.pendingKey !== null) return bindings.pendingKey;
  return bindings.fallbackKey;
}

/** 作用域是否仍在探测中（进度/取消按钮依据）。 */
export function isScopeProbing(scope: DiscProbeScopeState): boolean {
  return scope.status === "probing";
}

/**
 * 所有仍在探测中的作用域（「另一盘探测中」横幅；按开始时间升序）。
 *
 * `excludeKey` 用于排除当前展示的光驱。
 */
export function probingScopes(
  state: DiscProbeStateByScope,
  excludeKey: DiscProbeScopeKey | null = null,
): Array<{ key: DiscProbeScopeKey; drive: string | null; scope: DiscProbeScopeState }> {
  return Object.entries(state)
    .filter(
      ([key, scope]) =>
        key !== excludeKey && scope.status === "probing" && scope.probeId !== null,
    )
    .map(([key, scope]) => ({ key, drive: scopeKeyDrive(key), scope }))
    .sort((left, right) => (left.scope.startedAt ?? 0) - (right.scope.startedAt ?? 0));
}

/** R124：纯 reducer。 */
export function discProbeReducer(
  state: DiscProbeStateByScope,
  action: DiscProbeAction,
): DiscProbeStateByScope {
  switch (action.type) {
    case "start": {
      // 新探测开始：清空该作用域上一轮 session（标题/选择/错误/提示/计时），
      // 其它作用域完全不动（G: 探测不影响 F: 已探测的标题）。
      const prior = getDiscProbeScope(state, action.key);
      return patchScope(state, action.key, {
        status: "probing",
        probeId: null,
        lastProbeId: prior.probeId ?? prior.lastProbeId,
        phase: "starting",
        message: null,
        hk: null,
        startedAt: action.now,
        titles: null,
        selected: EMPTY_SELECTION,
        error: null,
        notice: null,
        probedAt: null,
        lastEventAt: null,
      });
    }

    case "event": {
      const prior = getDiscProbeScope(state, action.key);
      // 旧探测的迟到事件（同一作用域已换成新 probe，或上一轮 probe 的重复事件）不得污染
      // 新 session；当前 probe 的事件必须 probeId 完全一致才接受。
      if (prior.probeId !== null) {
        if (prior.probeId !== action.event.probeId) return state;
      } else if (prior.lastProbeId === action.event.probeId) {
        return state;
      }
      const terminal = isProbeTerminalPhase(action.event.phase);
      const status: DiscProbeSessionStatus = terminal
        ? action.event.phase === "done"
          ? "done"
          : action.event.phase === "error"
            ? "error"
            : "cancelled"
        : "probing";
      return patchScope(state, action.key, {
        status,
        // 终态后不再持有 probeId（取消按钮不得对准已结束探测）；进度中绑定本次 probeId。
        probeId: terminal ? null : action.event.probeId,
        lastProbeId: action.event.probeId,
        phase: action.event.phase,
        message: action.event.message,
        hk: action.event.hk,
        startedAt:
          prior.startedAt ??
          Math.max(0, action.now - Math.max(0, action.event.elapsedMs)),
        lastEventAt: action.now,
      });
    }

    case "sync": {
      // 页面重挂/切盘后按后端 `disc_probe_status` 恢复活动 probe（不访问设备）。
      let next = state;
      const activeIds = new Set(action.probes.map((entry) => entry.probe.probeId));
      for (const entry of action.probes) {
        const prior = getDiscProbeScope(next, entry.key);
        // 本页面已有一个不同 probe 在跑（本地更新）→ 以本地为准，避免状态回滚。
        if (
          prior.status === "probing" &&
          prior.probeId !== null &&
          prior.probeId !== entry.probe.probeId
        ) {
          continue;
        }
        next = patchScope(next, entry.key, {
          status: "probing",
          probeId: entry.probe.probeId,
          lastProbeId: entry.probe.probeId,
          phase: entry.probe.phase,
          message: entry.probe.message === "" ? null : entry.probe.message,
          hk: prior.hk,
          startedAt:
            prior.startedAt ??
            Math.max(0, action.now - Math.max(0, entry.probe.elapsedMs)),
          error: null,
          notice: null,
          lastEventAt: action.now,
        });
      }
      // 本地记录为 probing、后端列表已无该 probe → 会话已结束（页面重挂可能错过结果）。
      for (const [key, scope] of Object.entries(next)) {
        if (scope.status !== "probing") continue;
        if (activeIds.has(scope.probeId ?? "")) continue;
        // 刚 start 的探测可能尚未完成 try_begin 占槽 → 给 5s 宽限，避免误判。
        if (scope.startedAt !== null && action.now - scope.startedAt < 5_000) continue;
        next = patchScope(next, key, {
          status: "idle",
          probeId: null,
          lastProbeId: scope.probeId,
          phase: null,
          message: null,
          startedAt: null,
          notice:
            tr("该光驱的读取已在后台结束，请重新点击「读取视频列表」。"),
        });
      }
      return next;
    }

    case "success": {
      const prior = getDiscProbeScope(state, action.key);
      return patchScope(state, action.key, {
        status: "done",
        probeId: null,
        lastProbeId: prior.probeId ?? prior.lastProbeId,
        phase: prior.phase ?? "done",
        hk: null,
        startedAt: null,
        titles: action.titles,
        selected: action.selected,
        error: null,
        notice: null,
        probedAt: action.now,
        lastEventAt: action.now,
      });
    }

    case "failure": {
      const prior = getDiscProbeScope(state, action.key);
      return patchScope(state, action.key, {
        status: "error",
        probeId: null,
        lastProbeId: prior.probeId ?? prior.lastProbeId,
        startedAt: null,
        error: action.error,
        notice: null,
      });
    }

    case "cancelled": {
      const prior = getDiscProbeScope(state, action.key);
      return patchScope(state, action.key, {
        status: "cancelled",
        probeId: null,
        lastProbeId: prior.probeId ?? prior.lastProbeId,
        phase: "cancelled",
        startedAt: null,
        error: null,
        notice: action.notice,
      });
    }

    case "select":
      return patchScope(state, action.key, { selected: action.selected });

    case "clearTitles":
      return patchScope(state, action.key, {
        titles: null,
        selected: EMPTY_SELECTION,
        probedAt: null,
        error: action.error,
      });

    case "clearError":
      return patchScope(state, action.key, { error: null });

    case "clearNotice":
      return patchScope(state, action.key, { notice: null });

    case "eject": {
      // R123/R124：真正 eject 只清对应盘（不误清其它光驱的标题/探测状态）。
      const prior = getDiscProbeScope(state, action.key);
      return patchScope(state, action.key, {
        status: "idle",
        probeId: null,
        lastProbeId: prior.probeId ?? prior.lastProbeId,
        phase: null,
        message: null,
        hk: null,
        startedAt: null,
        titles: null,
        selected: EMPTY_SELECTION,
        error: null,
        notice: prior.titles === null ? null : tr("光盘已弹出，该光驱的标题列表已清空。"),
        probedAt: null,
        lastEventAt: null,
      });
    }

    default: {
      // 穷尽性检查：未知 action 原样返回（不 panic）。
      return state;
    }
  }
}
