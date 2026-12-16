/**
 * R125：BD/DVD + CD 抓取「按光驱多槽位并行」前端 reducer 单测。
 *
 * 运行：`node app/src/lib/parallelRipJobs.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；本文件与被测模块均无运行时依赖。）
 *
 * 覆盖：
 * - F BD 事件不覆盖 G BD 视图；两盘并行状态同时保留；
 * - 另一盘在跑时启动当前盘（startBusy 按盘、互不禁用）；
 * - 取消/终态只影响指定 jobId+drive；
 * - 事件按 drive/jobId 路由（含无 drive 的 ISO 事件按 jobId 映射）；
 * - sync（页面重挂）恢复所有盘的 active/last，且终态快照不回滚；
 * - 弹盘只清对应盘；CD 多槽位/按 jobId 取消/结果按盘。
 */

import {
  BD_RIP_UNKNOWN_SCOPE,
  bdRipActiveScopes,
  bdRipDriveScopeKey,
  bdRipJobsReducer,
  bdRipScopeKeyForEvent,
  canStartCdRipJob,
  cdRipDriveScopeKey,
  cdRipJobsReducer,
  cdRipScopeKeyForEvent,
  EMPTY_BD_RIP_JOBS,
  EMPTY_CD_RIP_JOBS,
  emptyBdRipJob,
  emptyCdRipJob,
  getBdRipJob,
  getBdRipJobForDrive,
  getCdRipJob,
  isBdRipTerminalPhase,
  isCdRipJobRunning,
  isCdRipTerminalPhase,
  normalizeDriveLetter,
} from "./parallelRipJobs.ts";
import type { BdRipJobsState, CdRipJobsState } from "./parallelRipJobs.ts";
import type {
  BdRipActiveDto,
  BdRipEventDto,
  BdRipLastJobDto,
  CdActiveJobDto,
  CdLastJobDto,
  CdProgressEventDto,
} from "./types.ts";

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

function bdEvent(overrides: Partial<BdRipEventDto>): BdRipEventDto {
  return {
    jobId: "bd-F",
    drive: "F",
    phase: "ripping",
    titleId: 0,
    titleIndex: 0,
    titleCount: 2,
    percent: 20,
    titlePercent: 40,
    message: "抓取中",
    hkStalled: false,
    stalled: false,
    stallKind: null,
    stalledSeconds: null,
    round: 0,
    maxRounds: 1,
    errorKind: null,
    retryable: false,
    at: "2026-11-30T00:00:00Z",
    ...overrides,
  };
}

function bdActive(overrides: Partial<BdRipActiveDto>): BdRipActiveDto {
  return {
    jobId: "bd-F",
    drive: "F",
    source: "disc:0",
    outputDir: "D:\\Rips",
    phase: "ripping",
    percent: 25,
    titleId: 0,
    titleIndex: 0,
    titleCount: 2,
    message: "读取标题",
    hkStalled: false,
    stalled: false,
    stallKind: null,
    stalledSeconds: null,
    stallAbortSeconds: 120,
    round: 0,
    maxRounds: 1,
    errorKind: null,
    retryable: false,
    startedAt: "2026-11-30T00:00:00Z",
    ...overrides,
  };
}

function bdLast(overrides: Partial<BdRipLastJobDto>): BdRipLastJobDto {
  return {
    jobId: "bd-F",
    drive: "F",
    source: "disc:0",
    outputDir: "D:\\Rips",
    startedAt: "2026-11-30T00:00:00Z",
    finishedAt: "2026-11-30T00:10:00Z",
    ok: true,
    error: null,
    result: null,
    ...overrides,
  };
}

function cdEvent(overrides: Partial<CdProgressEventDto>): CdProgressEventDto {
  return {
    jobId: "cd-G",
    drive: "G",
    phase: "reading",
    percent: 30,
    track: 2,
    message: "读取轨道 2",
    attempt: 1,
    maxAttempts: 2,
    round: 0,
    errorKind: null,
    retryable: false,
    stallSeconds: null,
    fallback: null,
    at: "2026-11-30T00:00:00Z",
    ...overrides,
  };
}

function cdActive(overrides: Partial<CdActiveJobDto>): CdActiveJobDto {
  return {
    jobId: "cd-G",
    drive: "G",
    phase: "reading",
    percent: 30,
    track: 2,
    message: "读取轨道 2",
    attempt: 1,
    maxAttempts: 2,
    round: 0,
    errorKind: null,
    retryable: false,
    stallSeconds: null,
    fallback: null,
    startedAt: "2026-11-30T00:00:00Z",
    ...overrides,
  };
}

function cdLast(overrides: Partial<CdLastJobDto>): CdLastJobDto {
  return {
    jobId: "cd-G",
    drive: "G",
    startedAt: "2026-11-30T00:00:00Z",
    finishedAt: "2026-11-30T00:10:00Z",
    ok: true,
    error: null,
    result: null,
    ...overrides,
  };
}

/* ─── 基础选择器 ───────────────────────────────────────────────────────── */

eq("normalize f → F", normalizeDriveLetter(" f "), "F");
eq("normalize f: → F", normalizeDriveLetter("f:"), "F");
eq("normalize F:\\ → F", normalizeDriveLetter("F:\\"), "F");
eq("normalize invalid", normalizeDriveLetter("1"), null);
eq("normalize ZZ invalid", normalizeDriveLetter("ZZ"), null);
eq("normalize empty invalid", normalizeDriveLetter(""), null);
eq("normalize null invalid", normalizeDriveLetter(null), null);
// Linux 光驱：canonical `sr0`–`sr35`（接受大小写与 /dev/ 前缀）。
eq("normalize linux sr0", normalizeDriveLetter("sr0"), "sr0");
eq("normalize linux SR0", normalizeDriveLetter("SR0"), "sr0");
eq("normalize linux /dev/sr0", normalizeDriveLetter("/dev/sr0"), "sr0");
eq("normalize linux /dev/SR1", normalizeDriveLetter("/dev/SR1"), "sr1");
eq("normalize linux sr35", normalizeDriveLetter("sr35"), "sr35");
eq("normalize linux sr36 invalid", normalizeDriveLetter("sr36"), null);
eq("normalize linux sr00 invalid", normalizeDriveLetter("sr00"), null);
eq("normalize linux sr-1 invalid", normalizeDriveLetter("sr-1"), null);
eq("normalize linux ../sr0 invalid", normalizeDriveLetter("../sr0"), null);
eq("bd scope drive", bdRipDriveScopeKey("f:"), "disc:F");
eq("bd scope F", bdRipDriveScopeKey("F"), "disc:F");
eq("cd scope G", cdRipDriveScopeKey("g"), "cd:G");
eq("bd scope linux /dev/sr1", bdRipDriveScopeKey("/dev/sr1"), "disc:sr1");
eq("bd scope linux sr0", bdRipDriveScopeKey("sr0"), "disc:sr0");
eq("cd scope linux /dev/sr0", cdRipDriveScopeKey("/dev/sr0"), "cd:sr0");
eq("bd scope linux sr36 invalid", bdRipDriveScopeKey("sr36"), null);
eq("bd scope linux ../sr0 invalid", bdRipDriveScopeKey("../sr0"), null);
check("bd terminal done", isBdRipTerminalPhase("done"));
check("bd terminal partial", isBdRipTerminalPhase("partial"));
check("bd non-terminal ripping", !isBdRipTerminalPhase("ripping"));
check("cd terminal cancelled", isCdRipTerminalPhase("cancelled"));
eq("empty bd view", getBdRipJob(EMPTY_BD_RIP_JOBS, "disc:F").jobId, null);
eq("empty bd view key", emptyBdRipJob("disc:F").key, "disc:F");
eq("empty cd view key", emptyCdRipJob("g").key, "cd:G");
eq("empty linux bd view key", emptyBdRipJob("disc:sr0").key, "disc:sr0");
eq("get linux bd view null for traversal", getBdRipJobForDrive(EMPTY_BD_RIP_JOBS, "../sr0"), null);

/* ─── BD：F/G 双盘并行互不覆盖 ─────────────────────────────────────────── */

let bd = EMPTY_BD_RIP_JOBS;
bd = bdRipJobsReducer(bd, {
  type: "started",
  key: "disc:F",
  drive: "F",
  jobId: "bd-F",
  now: now(),
});
bd = bdRipJobsReducer(bd, {
  type: "started",
  key: "disc:G",
  drive: "G",
  jobId: "bd-G",
  now: now(),
});
eq("BD 两盘都记录 jobId", [getBdRipJobForDrive(bd, "F")?.jobId, getBdRipJobForDrive(bd, "G")?.jobId], [
  "bd-F",
  "bd-G",
]);

bd = bdRipJobsReducer(bd, {
  type: "event",
  event: bdEvent({ jobId: "bd-F", drive: "F", percent: 35, phase: "ripping", message: "F 35%" }),
  now: now(),
});
bd = bdRipJobsReducer(bd, {
  type: "event",
  event: bdEvent({ jobId: "bd-G", drive: "G", percent: 10, phase: "starting", message: "G 10%" }),
  now: now(),
});
eq("BD F 进度独立", getBdRipJobForDrive(bd, "F")?.percent, 35);
eq("BD G 进度独立", getBdRipJobForDrive(bd, "G")?.percent, 10);
eq("BD 事件按 drive 路由", bdRipScopeKeyForEvent(bd, { jobId: "bd-F", drive: "F" }), "disc:F");
eq("BD 活动任务数", bdRipActiveScopes(bd).length, 2);

// F 终态只影响 F（G 继续跑）。
bd = bdRipJobsReducer(bd, {
  type: "event",
  event: bdEvent({ jobId: "bd-F", drive: "F", phase: "done", percent: 100, message: "F 完成" }),
  now: now(),
});
bd = bdRipJobsReducer(bd, { type: "syncLast", last: bdLast({ jobId: "bd-F", drive: "F" }), now: now() });
eq("BD F 终态", getBdRipJobForDrive(bd, "F")?.terminal?.phase, "done");
eq("BD G 未受 F 终态影响", getBdRipJobForDrive(bd, "G")?.terminal, null);
eq("BD G 仍活动", getBdRipJobForDrive(bd, "G")?.jobId, "bd-G");
eq("BD F 结果", getBdRipJobForDrive(bd, "F")?.last?.jobId, "bd-F");
eq("BD 活动任务数（F 完成后）", bdRipActiveScopes(bd).length, 1);

// 取消请求只标记对应盘。
bd = bdRipJobsReducer(bd, { type: "cancelBusy", key: "disc:G", busy: true });
eq("BD G 取消中", getBdRipJobForDrive(bd, "G")?.cancelBusy, true);
eq("BD F 不在取消中", getBdRipJobForDrive(bd, "F")?.cancelBusy, false);

/* ─── BD：另一盘在跑时可启动当前盘（startBusy 按盘）───────────────────── */

let bd2: BdRipJobsState = EMPTY_BD_RIP_JOBS;
bd2 = bdRipJobsReducer(bd2, { type: "startRequest", key: "disc:F", drive: "F", now: now() });
eq("F startBusy", getBdRipJobForDrive(bd2, "F")?.startBusy, true);
// G 盘仍可启动（不受 F startBusy 影响）。
bd2 = bdRipJobsReducer(bd2, { type: "startRequest", key: "disc:G", drive: "G", now: now() });
eq("G startBusy 独立", getBdRipJobForDrive(bd2, "G")?.startBusy, true);
eq("F startBusy 保持", getBdRipJobForDrive(bd2, "F")?.startBusy, true);
// G 启动失败只写 G。
bd2 = bdRipJobsReducer(bd2, { type: "startFailed", key: "disc:G", error: "[DRIVE_BUSY] G 忙", now: now() });
eq("G 启动错误按盘", getBdRipJobForDrive(bd2, "G")?.startError, "[DRIVE_BUSY] G 忙");
eq("F 无启动错误", getBdRipJobForDrive(bd2, "F")?.startError, null);
eq("G 启动结束", getBdRipJobForDrive(bd2, "G")?.startBusy, false);

/* ─── BD：无 drive（ISO）事件按 jobId 映射，不污染物理盘 ───────────────── */

let bd3: BdRipJobsState = EMPTY_BD_RIP_JOBS;
bd3 = bdRipJobsReducer(bd3, {
  type: "started",
  key: "iso:D:\\a.iso",
  drive: null,
  jobId: "bd-iso",
  now: now(),
});
bd3 = bdRipJobsReducer(bd3, {
  type: "started",
  key: "disc:G",
  drive: "G",
  jobId: "bd-G",
  now: now(),
});
bd3 = bdRipJobsReducer(bd3, {
  type: "event",
  event: bdEvent({ jobId: "bd-iso", drive: null, percent: 55, message: "ISO 55%" }),
  now: now(),
});
eq(
  "ISO 事件按 jobId 回到 ISO 作用域",
  getBdRipJob(bd3, "iso:D:\\a.iso").percent,
  55,
);
eq("ISO 事件不污染 G", getBdRipJob(bd3, "disc:G").percent, 0);
eq(
  "未知 drive 的未知 jobId 落到保守作用域",
  bdRipScopeKeyForEvent(bd3, { jobId: "bd-new", drive: null }),
  BD_RIP_UNKNOWN_SCOPE,
);

/* ─── BD：sync（页面重挂）恢复所有盘 + 终态不被回滚 ───────────────────── */

let bd4: BdRipJobsState = EMPTY_BD_RIP_JOBS;
bd4 = bdRipJobsReducer(bd4, {
  type: "sync",
  active: [bdActive({ jobId: "bd-F", drive: "F", percent: 42 }), bdActive({ jobId: "bd-G", drive: "G", percent: 7 })],
  last: [bdLast({ jobId: "bd-old-F", drive: "F" })],
  now: now(),
});
eq("sync 恢复 F 活动", getBdRipJobForDrive(bd4, "F")?.jobId, "bd-F");
eq("sync 恢复 G 活动", getBdRipJobForDrive(bd4, "G")?.jobId, "bd-G");
eq("sync 恢复 F 最近结果", getBdRipJobForDrive(bd4, "F")?.last?.jobId, "bd-old-F");
// 终态事件后再来旧的 active 快照 → 不得回滚。
bd4 = bdRipJobsReducer(bd4, {
  type: "event",
  event: bdEvent({ jobId: "bd-F", drive: "F", phase: "done", percent: 100 }),
  now: now(),
});
bd4 = bdRipJobsReducer(bd4, {
  type: "syncActive",
  active: bdActive({ jobId: "bd-F", drive: "F", percent: 42 }),
  now: now(),
});
eq("终态不被迟到 active 回滚", getBdRipJobForDrive(bd4, "F")?.terminal?.phase, "done");
eq("终态后 active 清空", getBdRipJobForDrive(bd4, "F")?.active, null);

/* ─── BD：弹盘只清对应盘 ───────────────────────────────────────────────── */

const quick = bdRipJobsReducer(bd4, {
  type: "sync", active: [], last: [bdLast({ jobId: "bd-G", drive: "G" })], now: now(),
});
eq("仅凭准确的结束结果释放抓取状态", getBdRipJobForDrive(quick, "G")?.jobId, null);
eq("结束结果保留供拆集", getBdRipJobForDrive(quick, "G")?.last?.jobId, "bd-G");
const stale = bdRipJobsReducer(quick, {
  type: "syncActive", active: bdActive({ jobId: "bd-G", drive: "G", percent: 49 }), now: now(),
});
eq("旧进度不能重锁已完成的结果", getBdRipJobForDrive(stale, "G")?.jobId, null);
let bd5: BdRipJobsState = EMPTY_BD_RIP_JOBS;
bd5 = bdRipJobsReducer(bd5, { type: "started", key: "disc:F", drive: "F", jobId: "bd-F", now: now() });
bd5 = bdRipJobsReducer(bd5, { type: "started", key: "disc:G", drive: "G", jobId: "bd-G", now: now() });
bd5 = bdRipJobsReducer(bd5, { type: "eject", key: "disc:F", now: now() });
eq("弹 F 清 F", getBdRipJobForDrive(bd5, "F"), null);
eq("弹 F 保留 G", getBdRipJobForDrive(bd5, "G")?.jobId, "bd-G");
eq("弹 F 保留 G jobId 映射", bd5.jobScope["bd-G"], "disc:G");

/* ─── 启动回执与事件、快照乱序到达时，测速依据始终归属对应任务 ─── */
const receipt = {
  type: "started" as const, drive: "F", key: "disc:F", jobId: "fast-F", now: now(),
  rate: { mediaKind: "blu_ray" as const, totalBytes: 1e9, startedAtMs: 100 },
};
let tracked = bdRipJobsReducer(EMPTY_BD_RIP_JOBS, receipt);
eq("有回执、无事件也显示准备中", bdRipActiveScopes(tracked)[0]?.phase, "starting");
tracked = bdRipJobsReducer(tracked, {
  type: "started", drive: "G", key: "disc:G", jobId: "fast-G", now: now(),
  rate: { mediaKind: "dvd", totalBytes: 4e9, startedAtMs: 100 },
});
const rateEvent = bdEvent({ drive: "F", jobId: "fast-F", phase: "ripping", percent: 22 });
tracked = bdRipJobsReducer(tracked, { type: "event", event: rateEvent, now: now() });
tracked = bdRipJobsReducer(tracked, receipt);
eq("事件先到的进度不被启动回执归零", getBdRipJobForDrive(tracked, "F")?.percent, 22);
eq("F 保留蓝光字节数", getBdRipJobForDrive(tracked, "F")?.rate?.totalBytes, 1e9);
eq("G 仍然是 DVD", getBdRipJobForDrive(tracked, "G")?.rate?.mediaKind, "dvd");
tracked = bdRipJobsReducer(tracked, {
  type: "event", event: { ...rateEvent, phase: "done", percent: 100 }, now: now(),
});
tracked = bdRipJobsReducer(tracked, receipt);
eq("迟到回执不复活终态", bdRipActiveScopes(tracked).length, 1);
tracked = bdRipJobsReducer(tracked, {
  type: "event", event: { ...rateEvent, jobId: "new-F" }, now: now(),
});
eq("下一份任务不继承旧终态", bdRipActiveScopes(tracked).length, 2);
eq("下一份任务不继承大小", getBdRipJobForDrive(tracked, "F")?.rate, undefined);
tracked = bdRipJobsReducer(tracked, { type: "event", event: rateEvent, now: now() });
eq("旧任务的进度不会顶掉新任务", getBdRipJobForDrive(tracked, "F")?.jobId, "new-F");
const localFirst = bdRipJobsReducer(EMPTY_BD_RIP_JOBS, {
  type: "event", event: { ...rateEvent, drive: null }, now: now(),
});
const localBound = bdRipJobsReducer(localFirst, { ...receipt, drive: null, key: "iso:fixture.iso" });
eq("镜像来源归位后只保留一个活动任务", bdRipActiveScopes(localBound).length, 1);
eq("镜像绑定前的进度也应保留", getBdRipJob(localBound, "iso:fixture.iso").percent, 22);

/* ─── CD：O/S 双盘并行 + 按 jobId 取消/结果按盘 ────────────────────────── */

let cd: CdRipJobsState = EMPTY_CD_RIP_JOBS;
cd = cdRipJobsReducer(cd, { type: "started", drive: "O", jobId: "cd-O", now: now() });
cd = cdRipJobsReducer(cd, { type: "started", drive: "S", jobId: "cd-S", now: now() });
eq("CD 双盘并行 jobId", [getCdRipJob(cd, "O").jobId, getCdRipJob(cd, "S").jobId], ["cd-O", "cd-S"]);

cd = cdRipJobsReducer(cd, {
  type: "event",
  event: cdEvent({ jobId: "cd-O", drive: "O", percent: 40, message: "O 40%" }),
  now: now(),
});
cd = cdRipJobsReducer(cd, {
  type: "event",
  event: cdEvent({ jobId: "cd-S", drive: "S", percent: 5, message: "S 5%" }),
  now: now(),
});
eq("CD O 进度独立", getCdRipJob(cd, "O").percent, 40);
eq("CD S 进度独立", getCdRipJob(cd, "S").percent, 5);
eq("CD 事件按 drive 路由", cdRipScopeKeyForEvent(cd, { jobId: "cd-O", drive: "O" }), "cd:O");

// O 终态 + 结果只影响 O。
cd = cdRipJobsReducer(cd, {
  type: "event",
  event: cdEvent({ jobId: "cd-O", drive: "O", phase: "done", percent: 100 }),
  now: now(),
});
cd = cdRipJobsReducer(cd, { type: "syncLast", last: cdLast({ jobId: "cd-O", drive: "O" }), now: now() });
eq("CD O 终态", getCdRipJob(cd, "O").terminal?.phase, "done");
check("CD O 终态后可再次启动", canStartCdRipJob(getCdRipJob(cd, "O")));
eq("CD O 结果按盘", getCdRipJob(cd, "O").last?.jobId, "cd-O");
eq("CD S 未受影响", getCdRipJob(cd, "S").terminal, null);
eq("CD S 仍活动", getCdRipJob(cd, "S").jobId, "cd-S");

// 启动判据及错误按盘。
cd = cdRipJobsReducer(cd, { type: "startRequest", drive: "S", now: now() });
check("CD S 运行期间拒绝重复启动", !getCdRipJob(cd, "S").startBusy);
cd = cdRipJobsReducer(cd, { type: "startRequest", drive: "G", now: now() });
cd = cdRipJobsReducer(cd, { type: "startFailed", drive: "G", error: "[DRIVE_BUSY] G 忙", now: now() });
eq("CD G 启动错误按盘", getCdRipJob(cd, "G").startError, "[DRIVE_BUSY] G 忙");
eq("CD O 无启动错误", getCdRipJob(cd, "O").startError, null);

// 弹 S 只清 S。
cd = cdRipJobsReducer(cd, { type: "eject", drive: "S", now: now() });
eq("CD 弹 S 清 S", getCdRipJob(cd, "S").jobId, null);
eq("CD 弹 S 保留 O", getCdRipJob(cd, "O").last?.jobId, "cd-O");

/* ─── CD：sync 恢复（页面重挂）────────────────────────────────────────── */

let cd2: CdRipJobsState = EMPTY_CD_RIP_JOBS;
cd2 = cdRipJobsReducer(cd2, {
  type: "sync",
  active: [cdActive({ jobId: "cd-G", drive: "G" }), cdActive({ jobId: "cd-H", drive: "H" })],
  last: [cdLast({ jobId: "cd-old", drive: "G" })],
  now: now(),
});
eq("CD sync 恢复 G", getCdRipJob(cd2, "G").jobId, "cd-G");
eq("CD sync 恢复 H", getCdRipJob(cd2, "H").jobId, "cd-H");
eq("CD sync 恢复最近结果", getCdRipJob(cd2, "G").last?.jobId, "cd-old");

/* ─── CD：启动回复、事件与状态快照的交错 ───────────────────────────────────── */

// 后端的任务号使用毫秒时间戳和递增序号，而多个事件可能共享同一个秒级 at。
const firstCdId = "cd-1795996800000-9";
const nextCdId = "cd-1795996800000-10";
const cdStartedAt = "2026-11-30T00:00:00Z";
const cdFinishedAt = "2026-11-30T00:00:04Z";
const firstStarted = { type: "started" as const, jobId: firstCdId, drive: "G", startedAt: cdStartedAt };
const firstEvent = { jobId: firstCdId, drive: "G", at: cdFinishedAt };
for (const phase of ["done", "error", "cancelled"] as const) {
  let race = cdRipJobsReducer(EMPTY_CD_RIP_JOBS, { type: "startRequest", drive: "G", now: now() });
  check(`CD ${phase} 启动请求期间禁止重复启动`, !canStartCdRipJob(getCdRipJob(race, "G")));
  const event = cdEvent({ ...firstEvent, phase, percent: phase === "done" ? 100 : 0 });
  race = cdRipJobsReducer(race, { type: "event", event, now: now() });
  check(`CD ${phase} 提前结束后仍等待该启动回复`, !canStartCdRipJob(getCdRipJob(race, "G")));
  race = cdRipJobsReducer(race, { ...firstStarted, now: now() });
  const job = getCdRipJob(race, "G");
  check(`CD ${phase} 后可再次启动`, canStartCdRipJob(job) && !isCdRipJobRunning(job));
  eq(`CD ${phase} 早到终态与计时保留`, [job.jobId, job.phase, job.progress, job.startedAtMs], [
    firstCdId, phase, event, Date.parse(cdStartedAt),
  ]);

  const request = { id: 1, byDrive: race.byDrive };
  race = cdRipJobsReducer(race, {
    type: "sync", active: [cdActive({ jobId: firstCdId })], last: [], request, now: now(),
  });
  race = cdRipJobsReducer(race, { type: "event", event: cdEvent(firstEvent), now: now() });
  check(`CD ${phase} 后旧进度和快照不能复活任务`, getCdRipJob(race, "G") === job);
}

let cdRace = cdRipJobsReducer(EMPTY_CD_RIP_JOBS, { type: "startRequest", drive: "G", now: now() });
cdRace = cdRipJobsReducer(cdRace, { type: "event", event: cdEvent({ ...firstEvent, percent: 62 }), now: now() });
const afterReply = cdRipJobsReducer(cdRace, { ...firstStarted, now: now() });
eq("CD 启动回复保留先到的活动进度", getCdRipJob(afterReply, "G").percent, 62);
const oldRequest = { id: 1, byDrive: cdRace.byDrive };
cdRace = cdRipJobsReducer(cdRace, {
  type: "event", event: cdEvent({ jobId: nextCdId, drive: "G", at: cdFinishedAt, percent: 12 }), now: now(),
});
// 两个事件时间相同。早期任务的回复、进度和终态均晚于新任务。
cdRace = cdRipJobsReducer(cdRace, { ...firstStarted, now: now() });
cdRace = cdRipJobsReducer(cdRace, { type: "event", event: cdEvent(firstEvent), now: now() });
cdRace = cdRipJobsReducer(cdRace, {
  type: "event", event: cdEvent({ ...firstEvent, phase: "done", percent: 100 }), now: now(),
});
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync",
  active: [cdActive({ jobId: firstCdId }), cdActive({ jobId: "external-H", drive: "H", framesRead: 400 })],
  last: [cdLast({ jobId: "previous-G" })],
  request: oldRequest,
  now: now(),
});
const newJob = getCdRipJob(cdRace, "G");
eq("CD 新外部任务免受同盘旧回复、事件与混合快照覆盖", [
  newJob.jobId, newJob.percent, newJob.last, newJob.startBusy,
], [
  nextCdId, 12, null, false,
]);
eq("CD 同一次快照仍恢复未变化的 H", getCdRipJob(cdRace, "H").active?.framesRead, 400);

const staleProgressRequest = { id: 2, byDrive: cdRace.byDrive };
cdRace = cdRipJobsReducer(cdRace, {
  type: "event", event: cdEvent({ jobId: nextCdId, percent: 70, at: cdFinishedAt }), now: now(),
});
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [cdActive({ jobId: nextCdId, percent: 35 })], last: [],
  request: staleProgressRequest, now: now(),
});
eq("CD 在途快照仅补充同一任务的开始时间", [
  getCdRipJob(cdRace, "G").percent, getCdRipJob(cdRace, "G").startedAtMs,
], [70, Date.parse(cdStartedAt)]);

const earlierQuery = { id: 3, byDrive: cdRace.byDrive };
const laterQuery = { id: 4, byDrive: cdRace.byDrive };
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [cdActive({ jobId: nextCdId, percent: 81 })], last: [],
  request: laterQuery, now: now(),
});
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [cdActive({ jobId: nextCdId, percent: 75 })], last: [],
  request: earlierQuery, now: now(),
});
eq("CD 后发先到快照胜出", getCdRipJob(cdRace, "G").percent, 81);

cdRace = cdRipJobsReducer(cdRace, {
  type: "cancelBusy", drive: "G", jobId: nextCdId, busy: true,
});
cdRace = cdRipJobsReducer(cdRace, { type: "clear", drive: "G", now: now() });
cdRace = cdRipJobsReducer(cdRace, {
  type: "cancelBusy", drive: "G", jobId: firstCdId, busy: false,
});
check("CD 活动任务不可清空且旧取消回复不解锁新任务", getCdRipJob(cdRace, "G").cancelBusy);
check("CD 取消状态不传播到 H", !getCdRipJob(cdRace, "H").cancelBusy);

const result = cdLast({ jobId: nextCdId, startedAt: cdStartedAt, finishedAt: cdFinishedAt });
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [], last: [result], request: { id: 5, byDrive: cdRace.byDrive }, now: now(),
});
const restored = getCdRipJob(cdRace, "G");
check("CD 漏掉终态事件也可从 last 恢复可启动状态", canStartCdRipJob(restored) && !restored.cancelBusy);
eq("CD 快照终态恢复同一任务与时间", [restored.last, restored.phase, restored.terminal?.at], [
  result, "done", cdFinishedAt,
]);

const beforeClear = { id: 6, byDrive: cdRace.byDrive };
cdRace = cdRipJobsReducer(cdRace, { type: "clear", drive: "G", now: now() });
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [], last: [result], request: beforeClear, now: now(),
});
cdRace = cdRipJobsReducer(cdRace, {
  type: "event", event: cdEvent({ jobId: nextCdId, phase: "done", percent: 100 }), now: now(),
});
cdRace = cdRipJobsReducer(cdRace, {
  type: "sync", active: [], last: [result], request: { id: 7, byDrive: cdRace.byDrive }, now: now(),
});
eq("CD 清空后同一结果不会由迟到事件或刷新复现", [getCdRipJob(cdRace, "G").jobId, getCdRipJob(cdRace, "G").last], [
  null, null,
]);
check("CD 清空 G 保留 H 的活动任务", isCdRipJobRunning(getCdRipJob(cdRace, "H")));

const restartedJobId = "cd-1795996810000-0";
const afterRestart = cdRipJobsReducer(afterReply, {
  type: "sync", active: [cdActive({ jobId: restartedJobId, percent: 23 })], last: [],
  request: { id: 1, byDrive: afterReply.byDrive }, now: now(),
});
eq("CD WebUI 后端重启、序号重置后仍可恢复活动任务", [
  getCdRipJob(afterRestart, "G").jobId, getCdRipJob(afterRestart, "G").percent,
], [restartedJobId, 23]);

let unseenOld = cdRipJobsReducer(EMPTY_CD_RIP_JOBS, {
  type: "event", event: cdEvent({ ...firstEvent, jobId: nextCdId, percent: 18 }), now: now(),
});
unseenOld = cdRipJobsReducer(unseenOld, {
  type: "event", event: cdEvent({ ...firstEvent, phase: "cancelled" }), now: now(),
});
eq("CD 没见过的同秒旧终态也不抢占新任务", getCdRipJob(unseenOld, "G").jobId, nextCdId);
unseenOld = cdRipJobsReducer(unseenOld, {
  type: "event", event: cdEvent({ jobId: nextCdId, phase: "done", percent: 100 }), now: now(),
});
unseenOld = cdRipJobsReducer(unseenOld, { type: "clear", drive: "G", now: now() });
unseenOld = cdRipJobsReducer(unseenOld, {
  type: "event", event: cdEvent({ ...firstEvent, phase: "cancelled" }), now: now(),
});
eq("CD 清空后更旧的终态仍被忽略", getCdRipJob(unseenOld, "G").jobId, null);
unseenOld = cdRipJobsReducer(unseenOld, {
  type: "event", event: cdEvent({ jobId: restartedJobId, percent: 23 }), now: now(),
});
eq("CD 清空后接受外部新任务", getCdRipJob(unseenOld, "G").jobId, restartedJobId);

/* ─── Linux：sr0 / sr1 并行隔离、事件路由与非法标识拒绝 ─────────────────── */

let bdLinux: BdRipJobsState = EMPTY_BD_RIP_JOBS;
bdLinux = bdRipJobsReducer(bdLinux, {
  type: "started",
  key: "disc:sr0",
  drive: "/dev/sr0",
  jobId: "bd-sr0",
  now: now(),
});
bdLinux = bdRipJobsReducer(bdLinux, {
  type: "started",
  key: "disc:sr1",
  drive: "sr1",
  jobId: "bd-sr1",
  now: now(),
});
eq(
  "Linux BD sr0/sr1 各自 jobId",
  [getBdRipJobForDrive(bdLinux, "/dev/sr0")?.jobId, getBdRipJobForDrive(bdLinux, "sr1")?.jobId],
  ["bd-sr0", "bd-sr1"],
);
bdLinux = bdRipJobsReducer(bdLinux, {
  type: "event",
  event: bdEvent({ jobId: "bd-sr0", drive: "sr0", percent: 21, message: "sr0 21%" }),
  now: now(),
});
bdLinux = bdRipJobsReducer(bdLinux, {
  type: "event",
  event: bdEvent({ jobId: "bd-sr1", drive: "/dev/sr1", percent: 77, message: "sr1 77%" }),
  now: now(),
});
eq("Linux BD sr0 进度独立", getBdRipJobForDrive(bdLinux, "/dev/sr0")?.percent, 21);
eq("Linux BD sr1 进度独立", getBdRipJobForDrive(bdLinux, "sr1")?.percent, 77);
eq(
  "Linux BD 事件按 /dev/sr1 路由",
  bdRipScopeKeyForEvent(bdLinux, { jobId: "bd-sr1", drive: "/dev/sr1" }),
  "disc:sr1",
);
eq(
  "Linux BD 事件按 sr0 路由",
  bdRipScopeKeyForEvent(bdLinux, { jobId: "bd-sr0", drive: "SR0" }),
  "disc:sr0",
);
eq(
  "Linux BD 非法 sr36 事件不新建作用域",
  bdRipScopeKeyForEvent(bdLinux, { jobId: "bd-new", drive: "sr36" }),
  BD_RIP_UNKNOWN_SCOPE,
);
eq(
  "Linux BD 路径穿越 ../sr0 被拒绝",
  bdRipScopeKeyForEvent(bdLinux, { jobId: "bd-new", drive: "../sr0" }),
  BD_RIP_UNKNOWN_SCOPE,
);
eq("Linux BD 非法标识无法读取视图", getBdRipJobForDrive(bdLinux, "sr36"), null);
// sr0 终态/弹盘只影响 sr0，sr1 继续跑。
bdLinux = bdRipJobsReducer(bdLinux, {
  type: "event",
  event: bdEvent({ jobId: "bd-sr0", drive: "sr0", phase: "done", percent: 100 }),
  now: now(),
});
bdLinux = bdRipJobsReducer(bdLinux, { type: "eject", key: "disc:sr0", now: now() });
eq("Linux BD 弹 sr0 清 sr0", getBdRipJobForDrive(bdLinux, "sr0"), null);
eq("Linux BD 弹 sr0 保留 sr1", getBdRipJobForDrive(bdLinux, "/dev/sr1")?.jobId, "bd-sr1");
eq("Linux BD sr1 进度不丢", getBdRipJobForDrive(bdLinux, "sr1")?.percent, 77);

let cdLinux: CdRipJobsState = EMPTY_CD_RIP_JOBS;
cdLinux = cdRipJobsReducer(cdLinux, { type: "started", drive: "/dev/sr0", jobId: "cd-sr0", now: now() });
cdLinux = cdRipJobsReducer(cdLinux, { type: "started", drive: "sr1", jobId: "cd-sr1", now: now() });
eq(
  "Linux CD sr0/sr1 各自 jobId",
  [getCdRipJob(cdLinux, "/dev/sr0").jobId, getCdRipJob(cdLinux, "sr1").jobId],
  ["cd-sr0", "cd-sr1"],
);
cdLinux = cdRipJobsReducer(cdLinux, {
  type: "event",
  event: cdEvent({ jobId: "cd-sr0", drive: "sr0", percent: 12 }),
  now: now(),
});
cdLinux = cdRipJobsReducer(cdLinux, {
  type: "event",
  event: cdEvent({ jobId: "cd-sr1", drive: "/dev/sr1", percent: 88 }),
  now: now(),
});
eq("Linux CD sr0 进度独立", getCdRipJob(cdLinux, "SR0").percent, 12);
eq("Linux CD sr1 进度独立", getCdRipJob(cdLinux, "/dev/sr1").percent, 88);
eq(
  "Linux CD 事件按 /dev/sr0 路由",
  cdRipScopeKeyForEvent(cdLinux, { jobId: "cd-sr0", drive: "/dev/sr0" }),
  "cd:sr0",
);
eq(
  "Linux CD 非法 sr36 事件落到未知盘（不覆盖 sr0/sr1）",
  cdRipScopeKeyForEvent(cdLinux, { jobId: "cd-new", drive: "sr36" }),
  "cd:?",
);
cdLinux = cdRipJobsReducer(cdLinux, { type: "eject", drive: "sr0", now: now() });
eq("Linux CD 弹 sr0 清 sr0", getCdRipJob(cdLinux, "sr0").jobId, null);
eq("Linux CD 弹 sr0 保留 sr1", getCdRipJob(cdLinux, "/dev/sr1").jobId, "cd-sr1");

/* ─── 汇总 ─────────────────────────────────────────────────────────────── */

if (failures.length > 0) {
  for (const failure of failures) console.error(` - ${failure}`);
  throw new Error(`FAILED ${failures.length}/${assertions}`);
}
console.log(`ok ${assertions} assertions`);
