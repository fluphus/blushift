/**
 * R133：`app/src/lib/ripRate.ts` 纯函数单测。
 *
 * 运行：`node app/src/lib/ripRate.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；本文件与被测模块均无运行时依赖。）
 *
 * 覆盖：
 * - 百分比重置/回退、样本不足、CD frames、无总字节、终态；
 * - 重试轮次/停滞/校验编码阶段不显示错误速度；
 * - ETA 恒非负；BD/DVD 总字节与 1x 常量；格式化；
 * - 滚动窗口裁剪与重复采样去重。
 */

import {
  BD_1X_BYTES_PER_SEC,
  CD_1X_BYTES_PER_SEC,
  CD_AUDIO_FRAME_BYTES,
  DVD_1X_BYTES_PER_SEC,
  UHD_BD_1X_BYTES_PER_SEC,
  advanceRipRate,
  computeRipRate,
  describeRipRate,
  estimateRipBytes,
  formatRipDuration,
  formatRipEta,
  formatRipMBps,
  formatRipSpeedX,
  isRipMeasurablePhase,
  makeRipRateSample,
  normalizeRipRound,
  parseRipStartedAtMs,
  pushRipRateSample,
  resolveRipMediaKind,
  ripBytesPer1x,
  ripRateStageNote,
  ripTitleSizes,
} from "./ripRate.ts";
import type { RipRateInput, RipRateSample } from "./ripRate.ts";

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

function near(name: string, actual: number | null, expected: number, epsilon = 1e-6): void {
  check(
    `${name}（actual=${String(actual)}，expect≈${expected}）`,
    actual !== null && Math.abs(actual - expected) <= epsilon,
  );
}

const START = 1_700_000_000_000;

function baseInput(overrides: Partial<RipRateInput> = {}): RipRateInput {
  return {
    mediaKind: "blu_ray",
    phase: "ripping",
    terminal: false,
    nowMs: START + 2_000,
    startedAtMs: START,
    percent: 10,
    round: 0,
    framesRead: null,
    framesTotal: null,
    totalBytes: null,
    terminalElapsedMs: null,
    stalled: false,
    ...overrides,
  };
}

function sampleAt(
  atMs: number,
  percent: number,
  bytes: number | null,
  round: number | null = 0,
): RipRateSample {
  return { atMs, percent, bytes, round };
}

/* ─── 媒体/常量 ─────────────────────────────────────────────────────────── */

eq("resolve cd", resolveRipMediaKind("cd"), "cd");
eq("resolve dvd", resolveRipMediaKind("dvd"), "dvd");
eq("resolve bd", resolveRipMediaKind("blu_ray"), "blu_ray");
eq("resolve uhd 启发式", resolveRipMediaKind("blu_ray", true), "uhd_blu_ray");
eq("resolve unknown", resolveRipMediaKind("banana"), "unknown");
eq("resolve 缺省", resolveRipMediaKind(null), "unknown");
eq("cd 1x", ripBytesPer1x("cd"), CD_1X_BYTES_PER_SEC);
eq("cd 1x 常量", CD_1X_BYTES_PER_SEC, 176_400);
eq("cd 帧字节", CD_AUDIO_FRAME_BYTES, 2352);
eq("dvd 1x", ripBytesPer1x("dvd"), DVD_1X_BYTES_PER_SEC);
eq("bd 1x", ripBytesPer1x("blu_ray"), BD_1X_BYTES_PER_SEC);
eq("uhd 1x", ripBytesPer1x("uhd_blu_ray"), UHD_BD_1X_BYTES_PER_SEC);
eq("未知媒体 1x", ripBytesPer1x("unknown"), null);

/* ─── 阶段可测性/说明 ───────────────────────────────────────────────────── */

check("BD ripping 可测", isRipMeasurablePhase("blu_ray", "ripping"));
check("BD titleDone 连续可测", isRipMeasurablePhase("dvd", "titleDone"));
check("BD retrying 不可测", !isRipMeasurablePhase("blu_ray", "retrying"));
check("BD hashing 不可测", !isRipMeasurablePhase("blu_ray", "hashing"));
check("CD reading 可测", isRipMeasurablePhase("cd", "reading"));
check("CD encoding 不可测", !isRipMeasurablePhase("cd", "encoding"));
eq("BD retrying 说明", ripRateStageNote("blu_ray", "retrying"), "重试中");
eq("BD hashing 说明", ripRateStageNote("blu_ray", "hashing"), "校验中");
eq("BD hk 说明", ripRateStageNote("dvd", "hk"), "等待 HK");
eq("CD verifying 说明", ripRateStageNote("cd", "verifying"), "校验中");
eq("CD encoding 说明", ripRateStageNote("cd", "encoding"), "编码中");
eq("可测阶段无说明", ripRateStageNote("blu_ray", "ripping"), null);

/* ─── 字节估算（CD frames / BD/DVD 标题总字节）──────────────────────────── */

const cdBytes = estimateRipBytes({
  mediaKind: "cd",
  percent: 9.3,
  framesRead: 1_000,
  framesTotal: 10_000,
  totalBytes: null,
});
eq("CD 总字节 = 帧×2352", cdBytes.totalBytes, 10_000 * 2352);
eq("CD 已处理字节 = framesRead×2352", cdBytes.processedBytes, 1_000 * 2352);

const cdNoFrames = estimateRipBytes({
  mediaKind: "cd",
  percent: 50,
  framesRead: null,
  framesTotal: null,
});
eq("CD 无帧数不按整体 percent 伪造", cdNoFrames.processedBytes, null);
eq("CD 无帧数总字节 null", cdNoFrames.totalBytes, null);

const bdBytes = estimateRipBytes({
  mediaKind: "blu_ray",
  percent: 25,
  framesRead: null,
  framesTotal: null,
  totalBytes: 1_000_000,
});
eq("BD 总字节", bdBytes.totalBytes, 1_000_000);
eq("BD 已处理 = percent×total", bdBytes.processedBytes, 250_000);

const bdNoTotal = estimateRipBytes({
  mediaKind: "dvd",
  percent: 40,
  framesRead: null,
  framesTotal: null,
  totalBytes: null,
});
eq("无总字节 → total null", bdNoTotal.totalBytes, null);
eq("无总字节 → processed null", bdNoTotal.processedBytes, null);
eq("0 总字节视为未知", estimateRipBytes({ mediaKind: "blu_ray", percent: 10, totalBytes: 0 }).totalBytes, null);

/* ─── CD 实时速度/ETA（frames）──────────────────────────────────────────── */

const cdLive = computeRipRate(
  baseInput({
    mediaKind: "cd",
    phase: "reading",
    nowMs: START + 2_000,
    percent: 12.6,
    framesRead: 3_000,
    framesTotal: 10_000,
  }),
  [sampleAt(START, 10, 1_000 * 2352)],
);
const expectedCdRate = ((3_000 - 1_000) * 2352) / 2;
near("CD 速度 B/s", cdLive.speedBytesPerSec, expectedCdRate);
near("CD 倍速 = rate/176400", cdLive.speedX, expectedCdRate / 176_400);
near("CD 已用", cdLive.elapsedSeconds, 2);
near("CD 剩余 = 剩余字节/速度", cdLive.etaSeconds, (10_000 * 2352 - 3_000 * 2352) / expectedCdRate);
check("CD 可测", cdLive.measurable);
eq("CD 阶段说明", cdLive.stageNote, null);

/* ─── 样本不足（<1s）→ 不显示假速度 ─────────────────────────────────────── */

const tooShort = computeRipRate(
  baseInput({ nowMs: START + 500, percent: 10.2, totalBytes: 1_000_000 }),
  [sampleAt(START, 10, 100_000)],
);
eq("样本不足 → 速度 null", tooShort.speedBytesPerSec, null);
eq("样本不足 → ETA null", tooShort.etaSeconds, null);
eq("样本不足 → percent 速率 null", tooShort.percentPerSec, null);
near("样本不足仍显示已用", tooShort.elapsedSeconds, 0.5);
eq("样本不足 processed 仍可用", tooShort.processedBytes, 102_000);

/* ─── 百分比回退 / 重试轮次变化 → 重置冻结，绝不出现负 ETA ───────────────── */

const regressed = computeRipRate(
  baseInput({ nowMs: START + 2_000, percent: 34, totalBytes: 1_000_000, round: 0 }),
  [sampleAt(START, 40, 400_000), sampleAt(START + 1_000, 45, 450_000)],
);
eq("百分比回退 → 速度冻结 null", regressed.speedBytesPerSec, null);
eq("百分比回退 → ETA 冻结 null", regressed.etaSeconds, null);
check("百分比回退 ETA 非负", regressed.etaSeconds === null || regressed.etaSeconds >= 0);

const retried = computeRipRate(
  baseInput({ nowMs: START + 2_000, percent: 20, totalBytes: 1_000_000, round: 1 }),
  [sampleAt(START, 40, 400_000, 0), sampleAt(START + 1_000, 45, 450_000, 0)],
);
eq("重试轮次变化 → 速度冻结", retried.speedBytesPerSec, null);
eq("重试轮次变化 → ETA 冻结", retried.etaSeconds, null);

const bytesRegressed = computeRipRate(
  baseInput({
    mediaKind: "cd",
    phase: "reading",
    nowMs: START + 2_000,
    percent: 10,
    framesRead: 100,
    framesTotal: 10_000,
  }),
  [sampleAt(START, 9, 5_000 * 2352)],
);
eq("已处理字节回退 → 速度冻结", bytesRegressed.speedBytesPerSec, null);
eq("已处理字节回退 → ETA 冻结", bytesRegressed.etaSeconds, null);

/* ─── BD/DVD：总字节 → x / MB/s / ETA ───────────────────────────────────── */

const bdLive = computeRipRate(
  baseInput({
    mediaKind: "blu_ray",
    nowMs: START + 1_000,
    percent: 10,
    totalBytes: 45_000_000,
  }),
  [sampleAt(START, 0, 0)],
);
near("BD 速度", bdLive.speedBytesPerSec, 4_500_000);
near("BD 倍速 1.0x", bdLive.speedX, 1);
near("BD ETA", bdLive.etaSeconds, (45_000_000 - 4_500_000) / 4_500_000);

const dvdLive = computeRipRate(
  baseInput({
    mediaKind: "dvd",
    nowMs: START + 1_000,
    percent: 1,
    totalBytes: 1_385_000 * 100,
  }),
  [sampleAt(START, 0, 0)],
);
near("DVD 倍速 1.0x", dvdLive.speedX, 1);

const uhdLive = computeRipRate(
  baseInput({
    mediaKind: "uhd_blu_ray",
    nowMs: START + 1_000,
    percent: 1,
    totalBytes: 18_000_000 * 100,
  }),
  [sampleAt(START, 0, 0)],
);
near("UHD 倍速 1.0x", uhdLive.speedX, 1);

/* ─── 无总字节：MB/s 与 x 为 --，ETA 用百分比速率 ──────────────────────── */

const percentEta = computeRipRate(
  baseInput({ mediaKind: "blu_ray", nowMs: START + 1_000, percent: 30, totalBytes: null }),
  [sampleAt(START, 20, null)],
);
eq("无总字节 → 速度 null", percentEta.speedBytesPerSec, null);
eq("无总字节 → x null", percentEta.speedX, null);
near("无总字节 → percent 速率", percentEta.percentPerSec, 10);
near("无总字节 → ETA 用 percent", percentEta.etaSeconds, 7);
eq("无总字节 → 总字节 null", percentEta.totalBytes, null);

/* ─── UHD 启发式不可用时：MB/s 有、x 无 ───────────────────────────────── */

const unknownMedia = computeRipRate(
  baseInput({ mediaKind: "unknown", nowMs: START + 1_000, percent: 50, totalBytes: 10_000_000 }),
  [sampleAt(START, 0, 0)],
);
near("未知媒体仍可给 MB/s", unknownMedia.speedBytesPerSec, 5_000_000);
eq("未知媒体 x null", unknownMedia.speedX, null);

/* ─── 停滞/终态 ─────────────────────────────────────────────────────────── */

const stalled = computeRipRate(
  baseInput({ nowMs: START + 2_000, percent: 30, totalBytes: 1_000_000, stalled: true }),
  [sampleAt(START, 10, 100_000)],
);
eq("停滞 → 不可测", stalled.measurable, false);
eq("停滞 → 说明", stalled.stageNote, "停滞中");
eq("停滞 → 速度 null", stalled.speedBytesPerSec, null);
eq("停滞 → ETA null", stalled.etaSeconds, null);
near("停滞仍显示已用", stalled.elapsedSeconds, 2);

const terminal = computeRipRate(
  baseInput({
    nowMs: START + 60_000,
    phase: "done",
    terminal: true,
    percent: 100,
    terminalElapsedMs: 135_000,
    totalBytes: 1_000_000,
  }),
  [sampleAt(START, 10, 100_000)],
);
eq("终态 → 速度 null", terminal.speedBytesPerSec, null);
eq("终态 → ETA null", terminal.etaSeconds, null);
eq("终态 → 可测 false", terminal.measurable, false);
near("终态 → 已用取结果 elapsedMs", terminal.elapsedSeconds, 135);

const terminalNoResult = computeRipRate(
  baseInput({
    nowMs: START + 10_000,
    phase: "error",
    terminal: true,
    percent: 0,
    terminalElapsedMs: null,
  }),
  [],
);
near("终态无 elapsedMs → 本地计时兜底", terminalNoResult.elapsedSeconds, 10);

/* ─── 展示行（紧凑格式/阶段/终态）──────────────────────────────────────── */

const liveDisplay = describeRipRate(
  {
    elapsedSeconds: 135,
    speedBytesPerSec: 23_400_000,
    speedX: 1.8,
    etaSeconds: 220,
    percentPerSec: 1,
    processedBytes: 1,
    totalBytes: 2,
    measurable: true,
    stageNote: null,
  },
  false,
);
eq("实时行格式", liveDisplay.text, "1.8x · 23.4 MB/s · 已用 02:15 · 剩余 03:40");
eq("实时行分段数", liveDisplay.parts.length, 4);

const stageDisplay = describeRipRate(
  {
    elapsedSeconds: 75,
    speedBytesPerSec: null,
    speedX: null,
    etaSeconds: null,
    percentPerSec: null,
    processedBytes: null,
    totalBytes: null,
    measurable: false,
    stageNote: "校验中",
  },
  false,
);
eq("校验阶段行", stageDisplay.text, "校验中 · 已用 01:15");
eq("校验阶段 kind", stageDisplay.kind, "stage");

const terminalDisplay = describeRipRate(
  {
    elapsedSeconds: 3_725,
    speedBytesPerSec: null,
    speedX: null,
    etaSeconds: null,
    percentPerSec: null,
    processedBytes: null,
    totalBytes: null,
    measurable: false,
    stageNote: null,
  },
  true,
);
eq("终态只保留总耗时", terminalDisplay.text, "已用 1:02:05");
eq("终态 kind", terminalDisplay.kind, "terminal");

/* ─── 格式化 ────────────────────────────────────────────────────────────── */

eq("时长 mm:ss", formatRipDuration(135), "02:15");
eq("时长 h:mm:ss", formatRipDuration(3_725), "1:02:05");
eq("时长 0", formatRipDuration(0), "00:00");
eq("时长 null", formatRipDuration(null), "--");
eq("时长负数", formatRipDuration(-1), "--");
eq("倍速格式", formatRipSpeedX(1.83), "1.8x");
eq("倍速 null", formatRipSpeedX(null), "--");
eq("MB/s 格式", formatRipMBps(23_400_000), "23.4 MB/s");
eq("MB/s null", formatRipMBps(null), "--");
eq("ETA null", formatRipEta(null), "--");

/* ─── 滚动窗口：裁剪/去重/重置 ─────────────────────────────────────────── */

const pruned = pushRipRateSample(
  [
    sampleAt(START, 10, 100),
    sampleAt(START + 1_000, 20, 200),
    sampleAt(START + 2_000, 30, 300),
  ],
  sampleAt(START + 5_500, 40, 400),
);
eq("窗口外旧样本被裁剪", pruned.length, 1);
eq("裁剪后保留当前样本", pruned[0].atMs, START + 5_500);

const deduped = pushRipRateSample([sampleAt(START, 10, 100)], sampleAt(START, 10, 100));
eq("同一时刻重复采样去重", deduped.length, 1);

const reset = pushRipRateSample(
  [sampleAt(START, 40, 400), sampleAt(START + 500, 45, 450)],
  sampleAt(START + 1_000, 10, 100),
);
eq("百分比回退 → 只保留当前采样", reset.length, 1);
eq("回退采样时间", reset[0].atMs, START + 1_000);

const roundReset = pushRipRateSample(
  [sampleAt(START, 40, 400, 0)],
  sampleAt(START + 500, 45, 450, 1),
);
eq("轮次变化 → 重置", roundReset.length, 1);

/* ─── 采样构造/轮次归一化 ─────────────────────────────────────────────── */

const sample = makeRipRateSample(
  baseInput({
    mediaKind: "cd",
    phase: "reading",
    percent: 55,
    framesRead: 2_000,
    framesTotal: 4_000,
    round: 2,
  }),
);
eq("采样 percent", sample.percent, 55);
eq("采样字节", sample.bytes, 2_000 * 2352);
eq("采样轮次", sample.round, 2);
eq("轮次缺省", normalizeRipRound(undefined), null);
eq("轮次负数归零", normalizeRipRound(-3), 0);

/* ─── 开始时间解析（事件无 startedAt 的补记口径）───────────────────────── */

eq(
  "startedAt 解析",
  parseRipStartedAtMs("2026-11-30T00:00:00Z"),
  Date.parse("2026-11-30T00:00:00Z"),
);
eq("startedAt 非法", parseRipStartedAtMs("not-a-date"), null);
eq("startedAt 空串", parseRipStartedAtMs(""), null);
eq("startedAt null", parseRipStartedAtMs(null), null);

/* ─── 侧栏每个任务独立计速，时钟或另一台光驱触发重绘不应改变采样 ─── */

const mixed = [
  { id: 8, sizeBytes: 100_000_000 }, { id: 2, sizeBytes: 900_000_000 }, { id: 4, sizeBytes: null },
];
const sizes = ripTitleSizes(mixed, new Set([8, 2]));
eq("按实际请求顺序计算标题大小", sizes, { totalBytes: 1e9, titleSizes: [9e8, 1e8] });
eq("all 不知道各标题边界", ripTitleSizes(mixed.slice(0, 2), null), { totalBytes: 1e9 });
eq("含未知大小的标题", ripTitleSizes(mixed, null), { totalBytes: null });
eq("不使用不完整选择", ripTitleSizes(mixed, new Set([2, 9])), { totalBytes: null });
const bytesAt = (percent: number) => estimateRipBytes({ ...sizes, mediaKind: "blu_ray", percent }).processedBytes;
near("正片完成一半", bytesAt(25), 450_000_000);
near("正片和花絮交界", bytesAt(50), 900_000_000);
near("短花絮完成一半", bytesAt(75), 950_000_000);
near("最后一个标题", bytesAt(100), 1e9);

const read = (ms: number, percent: number, extra: Partial<RipRateInput> = {}) =>
  baseInput({ nowMs: START + ms, percent, ...sizes, ...extra });
const first = advanceRipRate(read(0, 20));
const second = advanceRipRate(read(1000, 21), first);
near("使用当前标题大小", second.stats.speedBytesPerSec, 18_000_000);
const tick = advanceRipRate(read(2950, 21), second);
near("跨盘进度不参与采样", tick.stats.speedBytesPerSec, 18_000_000);
near("重绘只更新已用时间", tick.stats.elapsedSeconds, 2.95);
eq("重绘不增加样本", tick.samples, second.samples);
const stale = advanceRipRate(read(4100, 21), tick);
eq("静默隐藏旧速度", stale.stats.speedBytesPerSec, null);
eq("静默隐藏旧剩余", stale.stats.etaSeconds, null);
eq("长时间断流重置", advanceRipRate(read(15000, 30), stale).stats.speedBytesPerSec, null);
for (const boundary of [{ phase: "hashing" }, { phase: "retry" }, { stalled: true }, { terminal: true }]) {
  const paused = advanceRipRate(read(1500, 21, boundary), second);
  eq("中断清除窗口", paused.samples, []);
  eq("恢复第一帧不跨阶段计速", advanceRipRate(read(2200, 22), paused).stats.speedBytesPerSec, null);
}
eq("重抓轮次变化", advanceRipRate(read(2000, 25, { round: 1 }), second).stats.speedBytesPerSec, null);
eq("更换大小基准", advanceRipRate(read(2000, 25, { totalBytes: 2e9 }), second).stats.speedBytesPerSec, null);
const slow = (ms: number, percent: number) => baseInput({ nowMs: START + ms, percent, totalBytes: 90e9 });
const sparse = advanceRipRate(slow(5000, 10.05), advanceRipRate(slow(0, 10)));
near("大盘稀疏读数有实际区间可测速", sparse.stats.speedBytesPerSec, 9_000_000);
const raw = (ms: number, processedBytes: number) =>
  baseInput({ mediaKind: "unknown", nowMs: START + ms, percent: 0, processedBytes });
const transfer = advanceRipRate(raw(2000, 45_000_000), advanceRipRate(raw(0, 5_000_000)));
near("仅有字节计数也能测速", transfer.stats.speedBytesPerSec, 20_000_000);
eq("未知介质不猜倍速", transfer.stats.speedX, null);
eq("未知总量无剩余时间", transfer.stats.etaSeconds, null);
eq("字节回退时重置", advanceRipRate(raw(3000, 100), transfer).stats.speedBytesPerSec, null);

/* ─── 输出 ─────────────────────────────────────────────────────────────── */

if (failures.length > 0) {
  for (const failure of failures) console.error(`  - ${failure}`);
  throw new Error(`FAILED ripRate ${failures.length}/${assertions}`);
}
console.log(`✓ ripRate 单测通过（${assertions} 条断言）`);
