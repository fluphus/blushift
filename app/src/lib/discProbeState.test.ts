/**
 * R124：标题探测「按光驱多槽位并行」前端纯 reducer/路由测试。
 *
 * 运行：`node app/src/lib/discProbeState.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；本文件与 discProbeState.ts 均无运行时依赖。）
 *
 * 覆盖：按 drive 作用域隔离（切换盘不丢另一盘结果/进度）、事件按 probeId+drive 路由、
 * 终端事件只影响对应 probe、sync 重挂恢复、eject 只清对应盘、R123 重复 inserted/updated 语义
 * （由 reducer 状态验证：成功后的其它盘事件/重复事件不清标题）。
 */

import {
  discProbeReducer,
  driveScopeKey,
  EMPTY_DISC_PROBE_SCOPE,
  getDiscProbeScope,
  probingScopes,
  routeProbeEventKey,
  scopeKeyDrive,
  sourceScopeKey,
} from "./discProbeState.ts";
import type { DiscProbeScopeKey, DiscProbeStateByScope } from "./discProbeState.ts";
import type { DiscProbeEventDto, DiscTitlesDto } from "./types.ts";

let assertions = 0;
const failures: string[] = [];

function check(name: string, condition: boolean): void {
  assertions += 1;
  if (!condition) failures.push(name);
}

function eq(name: string, actual: unknown, expected: unknown): void {
  const actualText = JSON.stringify(actual);
  const expectedText = JSON.stringify(expected);
  check(`${name}（actual=${actualText}，expect=${expectedText}）`, actualText === expectedText);
}

let clock = 1_000_000;
function now(): number {
  clock += 1_000;
  return clock;
}

function event(overrides: Partial<DiscProbeEventDto>): DiscProbeEventDto {
  return {
    probeId: "discprobe-1",
    drive: "F",
    phase: "probing",
    elapsedMs: 1200,
    message: "读取标题列表",
    hk: null,
    at: "2026-11-30T00:00:00Z",
    ...overrides,
  };
}

/** 构造最小 `DiscTitlesDto`（reducer 只保存/回读，不在测试里渲染）。 */
function titles(source: string, ids: number[]): DiscTitlesDto {
  return {
    source,
    drive: null,
    discIndex: null,
    cached: false,
    elapsedMs: 1,
    disc: {},
    titles: ids.map((id) => ({ id })),
    fakeDiagnostics: [],
    hk: {},
    messages: [],
    diagnostics: [],
    parser: {},
    killUnconfirmed: false,
    probeAttempts: 1,
    probeRetryRounds: 0,
    salvaged: false,
  } as unknown as DiscTitlesDto;
}

/* ─── 1. 作用域键：盘符归一化、非光盘来源按值 ─────────────────────────── */

eq("盘符 F → disc:F", driveScopeKey("F"), "disc:F");
eq("盘符 f: → disc:F", driveScopeKey("f:"), "disc:F");
eq("非盘符 drive → null", driveScopeKey("ZZ"), null);
eq("null drive → null", driveScopeKey(null), null);
// Linux 光驱：canonical `sr0`–`sr35`，接受 /dev/ 前缀与大小写。
eq("Linux sr0 → disc:sr0", driveScopeKey("sr0"), "disc:sr0");
eq("Linux /dev/sr0 → disc:sr0", driveScopeKey("/dev/sr0"), "disc:sr0");
eq("Linux /dev/SR35 → disc:sr35", driveScopeKey("/dev/SR35"), "disc:sr35");
eq("Linux sr36 越界 → null", driveScopeKey("sr36"), null);
eq("Linux ../sr0 路径穿越 → null", driveScopeKey("../sr0"), null);
eq("disc 来源键", sourceScopeKey({ sourceKind: "disc", drive: "g:", sourceValue: "" }), "disc:G");
eq(
  "Linux disc 来源键 /dev/sr1",
  sourceScopeKey({ sourceKind: "disc", drive: "/dev/sr1", sourceValue: "" }),
  "disc:sr1",
);
eq(
  "ISO 来源键按路径",
  sourceScopeKey({ sourceKind: "iso", drive: "F", sourceValue: " D:\\a.iso " }),
  "iso:D:\\a.iso",
);
eq("作用域键取盘符", scopeKeyDrive("disc:G"), "G");
eq("Linux 作用域键取盘符", scopeKeyDrive("disc:sr0"), "sr0");
eq("ISO 作用域无盘符", scopeKeyDrive("iso:D:\\a.iso"), null);
check(
  "空作用域为 idle 且无标题",
  EMPTY_DISC_PROBE_SCOPE.status === "idle" && EMPTY_DISC_PROBE_SCOPE.titles === null,
);

/* ─── 2. F:/G: 并行：开始/进度/结果互不影响 ──────────────────────────── */

{
  const fKey: DiscProbeScopeKey = "disc:F";
  const gKey: DiscProbeScopeKey = "disc:G";
  let state: DiscProbeStateByScope = {};
  state = discProbeReducer(state, { type: "start", key: fKey, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: fKey,
    event: event({ probeId: "probe-f", drive: "F", phase: "driveScan", elapsedMs: 300 }),
    now: now(),
  });
  // G: 开始探测（同时 F: 仍在探测）。
  state = discProbeReducer(state, { type: "start", key: gKey, now: now() });
  const fDuringG = getDiscProbeScope(state, fKey);
  check(
    "G: 开始后 F: 仍在探测",
    fDuringG.status === "probing" && fDuringG.probeId === "probe-f",
  );
  eq("F: 阶段不丢", fDuringG.phase, "driveScan");
  const gDuringF = getDiscProbeScope(state, gKey);
  check("F/G 各自 probeId", gDuringF.probeId === null && gDuringF.status === "probing");

  // G: 事件只改 G:。
  state = discProbeReducer(state, {
    type: "event",
    key: gKey,
    event: event({ probeId: "probe-g", drive: "G", phase: "probing", message: "读取 G 标题" }),
    now: now(),
  });
  eq("G: 事件写入 G", getDiscProbeScope(state, gKey).message, "读取 G 标题");
  eq("F: 消息不被 G 覆盖", getDiscProbeScope(state, fKey).message, "读取标题列表");

  // F: 先成功 → 写 F 标题/选择；G: 进度保持。
  state = discProbeReducer(state, {
    type: "success",
    key: fKey,
    titles: titles("disc:0", [0, 1]),
    selected: new Set([1]),
    now: now(),
  });
  const fDone = getDiscProbeScope(state, fKey);
  check("F: 成功状态 done", fDone.status === "done" && fDone.probeId === null);
  eq("F: 标题数量", fDone.titles?.titles.length, 2);
  eq("F: 选择保留", [...fDone.selected], [1]);
  const gStill = getDiscProbeScope(state, gKey);
  check("F: 成功后 G: 仍在探测", gStill.status === "probing" && gStill.probeId === "probe-g");

  // G: 成功 → 两个盘各自标题均保留。
  state = discProbeReducer(state, {
    type: "success",
    key: gKey,
    titles: titles("disc:1", [3]),
    selected: new Set([3]),
    now: now(),
  });
  eq("F: 标题仍保留", getDiscProbeScope(state, fKey).titles?.titles.length, 2);
  eq("G: 标题写入", getDiscProbeScope(state, gKey).titles?.titles.length, 1);
  eq("F: 数据源", getDiscProbeScope(state, fKey).titles?.source, "disc:0");
  eq("G: 数据源", getDiscProbeScope(state, gKey).titles?.source, "disc:1");
}

/* ─── 3. 事件路由：probeId 绑定优先，其次 drive，再 pending/fallback ───── */

{
  const bindings = new Map<string, DiscProbeScopeKey>([["probe-f", "disc:F"]]);
  eq(
    "probeId 已有绑定 → 对应作用域",
    routeProbeEventKey(
      { probeId: "probe-f", drive: null },
      { probeIdToKey: bindings, fallbackKey: "disc:G", pendingKey: null },
    ),
    "disc:F",
  );
  eq(
    "未绑定但带 drive → drive 作用域",
    routeProbeEventKey(
      { probeId: "probe-g", drive: "g:" },
      { probeIdToKey: bindings, fallbackKey: "disc:F", pendingKey: null },
    ),
    "disc:G",
  );
  eq(
    "Linux 未绑定但带 /dev/sr0 → disc:sr0",
    routeProbeEventKey(
      { probeId: "probe-sr0", drive: "/dev/sr0" },
      { probeIdToKey: bindings, fallbackKey: "disc:F", pendingKey: null },
    ),
    "disc:sr0",
  );
  eq(
    "Linux 非法 sr36 → 回退 fallback（不新建作用域）",
    routeProbeEventKey(
      { probeId: "probe-bad", drive: "sr36" },
      { probeIdToKey: bindings, fallbackKey: "disc:F", pendingKey: null },
    ),
    "disc:F",
  );
  eq(
    "无 drive 无绑定 → pending",
    routeProbeEventKey(
      { probeId: "probe-iso", drive: null },
      { probeIdToKey: bindings, fallbackKey: "disc:F", pendingKey: "iso:D:\\a.iso" },
    ),
    "iso:D:\\a.iso",
  );
  eq(
    "无 drive 无 pending → fallback",
    routeProbeEventKey(
      { probeId: "probe-x", drive: null },
      { probeIdToKey: bindings, fallbackKey: "disc:F", pendingKey: null },
    ),
    "disc:F",
  );
}

/* ─── 4. 旧 probe 迟到事件/终态只影响对应作用域 ───────────────────────── */

{
  const fKey: DiscProbeScopeKey = "disc:F";
  const gKey: DiscProbeScopeKey = "disc:G";
  let state: DiscProbeStateByScope = {};
  state = discProbeReducer(state, { type: "start", key: fKey, now: now() });
  state = discProbeReducer(state, { type: "start", key: gKey, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: fKey,
    event: event({ probeId: "probe-f", drive: "F", phase: "probing" }),
    now: now(),
  });
  state = discProbeReducer(state, {
    type: "event",
    key: gKey,
    event: event({ probeId: "probe-g", drive: "G", phase: "probing" }),
    now: now(),
  });

  // F: 进入新一轮探测（probeId 变 probe-f2）：旧 probe-f 的迟到事件必须被忽略。
  state = discProbeReducer(state, { type: "start", key: fKey, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: fKey,
    event: event({ probeId: "probe-f", drive: "F", phase: "error", message: "旧探测失败" }),
    now: now(),
  });
  const fNew = getDiscProbeScope(state, fKey);
  check("旧 probe 迟到 error 不污染新 session", fNew.status === "probing" && fNew.message === null);
  eq("G: 不受旧事件影响", getDiscProbeScope(state, gKey).probeId, "probe-g");

  // F: 新 probe 被取消 → 只有 F: 变 cancelled；G: 仍探测。
  state = discProbeReducer(state, {
    type: "event",
    key: fKey,
    event: event({
      probeId: "probe-f2",
      drive: "F",
      phase: "cancelled",
      message: "已取消",
    }),
    now: now(),
  });
  check("F: 取消为 cancelled", getDiscProbeScope(state, fKey).status === "cancelled");
  check("G: 仍探测", getDiscProbeScope(state, gKey).status === "probing");

  // G: 失败 → 只影响 G:。
  state = discProbeReducer(state, {
    type: "event",
    key: gKey,
    event: event({ probeId: "probe-g", drive: "G", phase: "error", message: "读取失败" }),
    now: now(),
  });
  eq("G: 失败状态", getDiscProbeScope(state, gKey).status, "error");
  eq("F: 仍保持 cancelled", getDiscProbeScope(state, fKey).status, "cancelled");
}

/* ─── 5. 取消/失败只清对应作用域 probeId；选择按盘隔离 ────────────────── */

{
  const fKey: DiscProbeScopeKey = "disc:F";
  const gKey: DiscProbeScopeKey = "disc:G";
  let state = discProbeReducer({}, { type: "select", key: fKey, selected: new Set([7]) });
  check("选择写入 F:", getDiscProbeScope(state, fKey).selected.has(7));
  check("G: 未选择", getDiscProbeScope(state, gKey).selected.size === 0);
  state = discProbeReducer(state, { type: "select", key: gKey, selected: new Set([8, 9]) });
  eq("F: 选择不被 G 覆盖", [...getDiscProbeScope(state, fKey).selected], [7]);
  eq("G: 选择独立", [...getDiscProbeScope(state, gKey).selected], [8, 9]);

  state = discProbeReducer(state, { type: "start", key: fKey, now: now() });
  check("start 清掉 F: 选择", getDiscProbeScope(state, fKey).selected.size === 0);
  eq("start 不清 G: 选择", getDiscProbeScope(state, gKey).selected.size, 2);
  state = discProbeReducer(state, { type: "failure", key: fKey, error: "[MAKEMKV_STALLED] x" });
  eq("失败只写 F: 错误", getDiscProbeScope(state, fKey).error, "[MAKEMKV_STALLED] x");
  eq("G: 无错误", getDiscProbeScope(state, gKey).error, null);
  state = discProbeReducer(state, { type: "clearError", key: fKey });
  eq("F: 错误可清", getDiscProbeScope(state, fKey).error, null);
}

/* ─── 6. 进度中「另一盘探测中」列表（切换盘可切回查看）───────────────── */

{
  const fKey: DiscProbeScopeKey = "disc:F";
  const gKey: DiscProbeScopeKey = "disc:G";
  let state: DiscProbeStateByScope = {};
  state = discProbeReducer(state, { type: "start", key: fKey, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: fKey,
    event: event({ probeId: "probe-f", drive: "F", phase: "probing" }),
    now: now(),
  });
  state = discProbeReducer(state, { type: "start", key: gKey, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: gKey,
    event: event({ probeId: "probe-g", drive: "G", phase: "probing" }),
    now: now(),
  });
  // 当前展示 G: → 其它探测只有 F:。
  const othersForG = probingScopes(state, gKey);
  eq("G 视角下另一盘探测：数量", othersForG.length, 1);
  eq("G 视角下另一盘：盘符", othersForG[0]?.drive, "F");
  eq("G 视角下另一盘：键", othersForG[0]?.key, fKey);
  // 当前展示 F: → 其它探测只有 G:；切回查看时状态仍在。
  const othersForF = probingScopes(state, fKey);
  eq("F 视角下另一盘探测：盘符", othersForF[0]?.drive, "G");
  eq("空状态无探测", probingScopes({}, null).length, 0);
}

/* ─── 7. sync：页面重挂按后端状态恢复；已结束会话降级提示 ─────────────── */

{
  // 模拟重挂：空 state + 后端仍有 F:/G: 两个活动探测。
  let state: DiscProbeStateByScope = discProbeReducer(
    {},
    {
      type: "sync",
      probes: [
        {
          key: "disc:F",
          probe: {
            probeId: "probe-f",
            drive: "F",
            elapsedMs: 3000,
            phase: "driveScan",
            message: "枚举光驱",
          },
        },
        {
          key: "disc:G",
          probe: {
            probeId: "probe-g",
            drive: "G",
            elapsedMs: 1000,
            phase: "probing",
            message: "读取 G 标题",
          },
        },
      ],
      now: now(),
    },
  );
  check("sync 恢复 F: probing", getDiscProbeScope(state, "disc:F").status === "probing");
  eq("sync 恢复 F: probeId", getDiscProbeScope(state, "disc:F").probeId, "probe-f");
  eq("sync 恢复 F: 阶段", getDiscProbeScope(state, "disc:F").phase, "driveScan");
  eq("sync 恢复 G: probeId", getDiscProbeScope(state, "disc:G").probeId, "probe-g");
  check(
    "sync 恢复 G: 计时起点（now-elapsed）",
    (getDiscProbeScope(state, "disc:G").startedAt ?? 0) > 0,
  );

  // F: 本地已有结果；sync 只带 G: → 不误清 F:。
  const withFResult = discProbeReducer(state, {
    type: "success",
    key: "disc:F",
    titles: titles("disc:0", [0]),
    selected: new Set([0]),
    now: now(),
  });
  const afterSync = discProbeReducer(withFResult, {
    type: "sync",
    probes: [
      {
        key: "disc:G",
        probe: {
          probeId: "probe-g",
          drive: "G",
          elapsedMs: 5000,
          phase: "hk",
          message: "HK 下载",
        },
      },
    ],
    now: now(),
  });
  eq("sync 不误清已完成的 F: 标题", getDiscProbeScope(afterSync, "disc:F").titles?.titles.length, 1);
  eq("sync 更新 G: 阶段", getDiscProbeScope(afterSync, "disc:G").phase, "hk");

  // 本地记录 probing、后端已无该 probe（页面重挂期间结束）→ 降级 idle + 提示；但给 5s 宽限。
  const stale = discProbeReducer(
    discProbeReducer({}, { type: "start", key: "disc:F", now: now() }),
    {
      type: "event",
      key: "disc:F",
      event: event({ probeId: "probe-stale", drive: "F", phase: "probing", elapsedMs: 10 }),
      now: now(),
    },
  );
  const fresh = discProbeReducer(stale, { type: "sync", probes: [], now: clock });
  eq("刚启动的探测在 sync 宽限内不被误清", getDiscProbeScope(fresh, "disc:F").status, "probing");
  const old = discProbeReducer(stale, { type: "sync", probes: [], now: clock + 10_000 });
  eq("旧 probing 会话在 sync 后降级 idle", getDiscProbeScope(old, "disc:F").status, "idle");
  eq("旧 probing 会话降级 probeId 清空", getDiscProbeScope(old, "disc:F").probeId, null);
  check(
    "旧 probing 会话给重新探测提示",
    (getDiscProbeScope(old, "disc:F").notice ?? "").includes("重新点击"),
  );
}

/* ─── 8. eject 只清对应盘；R123 重复 inserted/updated 语义（状态层）───── */

{
  const fKey: DiscProbeScopeKey = "disc:F";
  const gKey: DiscProbeScopeKey = "disc:G";
  let state: DiscProbeStateByScope = {};
  state = discProbeReducer(state, {
    type: "success",
    key: fKey,
    titles: titles("disc:0", [0, 1, 2]),
    selected: new Set([0, 1]),
    now: now(),
  });
  state = discProbeReducer(state, {
    type: "success",
    key: gKey,
    titles: titles("disc:1", [5]),
    selected: new Set([5]),
    now: now(),
  });
  // R123：探测成功后重复的 inserted/updated 不会调用 clearTitles（组件按「该盘 titles 非空」
  // 忽略）；这里直接验证 eject 前状态保持。
  eq("R123：F: 标题保持", getDiscProbeScope(state, fKey).titles?.titles.length, 3);
  eq("R123：F: 选择保持", getDiscProbeScope(state, fKey).selected.size, 2);

  state = discProbeReducer(state, { type: "eject", key: gKey });
  eq("eject G: 清 G 标题", getDiscProbeScope(state, gKey).titles, null);
  check("弹盘仅在实际清空标题时提示", getDiscProbeScope(state, gKey).notice !== null);
  state = discProbeReducer(state, { type: "eject", key: gKey });
  eq("重复弹盘不再提示已清空标题", getDiscProbeScope(state, gKey).notice, null);
  eq("eject G: 清 G 选择", getDiscProbeScope(state, gKey).selected.size, 0);
  eq("eject G: 不动 F 标题", getDiscProbeScope(state, fKey).titles?.titles.length, 3);
  eq("eject G: 不动 F 选择", getDiscProbeScope(state, fKey).selected.size, 2);

  state = discProbeReducer(state, { type: "eject", key: fKey });
  eq("eject F: 清 F 标题", getDiscProbeScope(state, fKey).titles, null);
  check("eject 后状态 idle", getDiscProbeScope(state, fKey).status === "idle");
}

/* ─── 9. 探测中状态/计时、重复终态幂等 ───────────────────────────────── */

{
  let state = discProbeReducer({}, { type: "start", key: "disc:F", now: 42 });
  eq("start 状态 probing", getDiscProbeScope(state, "disc:F").status, "probing");
  eq("start 计时起点", getDiscProbeScope(state, "disc:F").startedAt, 42);
  state = discProbeReducer(state, {
    type: "event",
    key: "disc:F",
    event: event({ probeId: "probe-f", phase: "probing", elapsedMs: 500 }),
    now: 1_542,
  });
  eq("事件保留 start 计时起点", getDiscProbeScope(state, "disc:F").startedAt, 42);
  // done 重复到达（invoke 结果与事件竞态）：仍是 done，不 panic、不误清。
  state = discProbeReducer(state, {
    type: "event",
    key: "disc:F",
    event: event({ probeId: "probe-f", phase: "done", elapsedMs: 2000 }),
    now: 2_000,
  });
  state = discProbeReducer(state, {
    type: "event",
    key: "disc:F",
    event: event({ probeId: "probe-f", phase: "done", elapsedMs: 2100 }),
    now: 2_100,
  });
  eq("重复 done 仍为 done", getDiscProbeScope(state, "disc:F").status, "done");
  eq("done 后 probeId 清空", getDiscProbeScope(state, "disc:F").probeId, null);
}

/* ─── 10. Linux：sr0 / sr1 作用域隔离（/dev/ 前缀与大小写归一）────────── */

{
  const sr0Key: DiscProbeScopeKey = "disc:sr0";
  const sr1Key: DiscProbeScopeKey = "disc:sr1";
  let state: DiscProbeStateByScope = {};
  state = discProbeReducer(state, { type: "start", key: sr0Key, now: now() });
  state = discProbeReducer(state, {
    type: "event",
    key: sr0Key,
    event: event({ probeId: "probe-sr0", drive: "/dev/sr0", phase: "probing" }),
    now: now(),
  });
  state = discProbeReducer(state, { type: "start", key: sr1Key, now: now() });
  eq("Linux sr0 探测中 probeId", getDiscProbeScope(state, sr0Key).probeId, "probe-sr0");
  eq("Linux sr1 探测中不复用 sr0 probeId", getDiscProbeScope(state, sr1Key).probeId, null);
  state = discProbeReducer(state, {
    type: "success",
    key: sr0Key,
    titles: titles("disc:sr0", [0, 1]),
    selected: new Set([1]),
    now: now(),
  });
  eq("Linux sr0 标题保留", getDiscProbeScope(state, sr0Key).titles?.titles.length, 2);
  eq("Linux sr1 无标题（不被 sr0 串台）", getDiscProbeScope(state, sr1Key).titles, null);
  eq(
    "Linux probeId 路由到 sr0",
    routeProbeEventKey(
      { probeId: "probe-sr0", drive: null },
      { probeIdToKey: new Map([["probe-sr0", sr0Key]]), fallbackKey: sr1Key, pendingKey: null },
    ),
    "disc:sr0",
  );
  state = discProbeReducer(state, { type: "eject", key: sr0Key });
  eq("Linux 弹 sr0 清 sr0 标题", getDiscProbeScope(state, sr0Key).titles, null);
  check("Linux 弹 sr0 不影响 sr1 探测", getDiscProbeScope(state, sr1Key).status === "probing");
}

/* ─── 11. 结果汇总 ───────────────────────────────────────────────────── */

if (failures.length > 0) {
  console.error(`[FAIL] discProbeReducer/路由：${failures.length} 项失败`);
  for (const failure of failures) console.error(` - ${failure}`);
  throw new Error(`${failures.length} assertions failed`);
}

console.log(
  `[ok] discProbeReducer/路由：${assertions} 项断言全部通过（未访问光驱、未发 IPC）`,
);
