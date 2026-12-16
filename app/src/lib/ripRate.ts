import { tr } from "../i18n/text.ts";
/**
 * R133：BD/DVD/CD 抓取「统一速度统计」纯函数层（x / MB/s / 已用 / 剩余）。
 *
 * 设计约束：
 * - **纯函数**：无 React/无 IPC/无运行时依赖，可用 `node app/src/lib/ripRate.test.ts` 直接单测；
 * - **不伪造**：样本不足（<1s）、无总字节、非可测阶段（校验/编码/重试/HK）→ 速度/ETA 为
 *   `null`，UI 显示 `--` 或阶段说明，绝不复用上一次的旧速度；
 * - **不倒退**：百分比回退 / 自动重抓轮次变化 / 已处理字节回退视为不连续，重置采样窗口并
 *   冻结速度/ETA（不会算出负 ETA 或负速度）；
 * - **平滑**：滚动 3s 窗口、最小跨度 1s（1–3s 平滑），事件抖动被窗口平均。
 *
 * 速度与进度的换算：
 * - CD：`framesRead/framesTotal`（`cd://event` R133 新增）× 2352 B/帧；CD 1x = 176,400 B/s；
 * - BD/DVD：所选标题 `sizeBytes` 之和为总字节，分标题抓取按各标题大小换算实际进度；
 *   BD 1x = 4.5 MB/s、DVD 1x = 1.385 MB/s、UHD BD 1x = 18 MB/s（产品定义常量）；
 * - 有直接字节计数的任务使用计数差值。
 * - 无总字节：MB/s 与 x 显示 `--`，ETA 仍可由整体百分比速率推算。
 *
 * UHD 判定是前端启发式（`bdrip.ts::looksLikeUhd`：2160p/4K 分辨率），不是 AACS/官方判型；
 * 仅用于选择 1x 常量，不影响抓取流程。
 */

/** 媒体类型（抓取速度统计口径；`uhd_blu_ray` 由 BD 蓝光 + UHD 启发式细分）。 */
export type RipMediaKind = "cd" | "dvd" | "blu_ray" | "uhd_blu_ray" | "unknown";

/** CD-DA 每帧字节数（Red Book：44.1 kHz × 16 bit × 2 ch / 75 帧 = 2352 B）。 */
export const CD_AUDIO_FRAME_BYTES = 2352;

/** CD 音频 1x 字节率（75 帧/s × 2352 B = 176,400 B/s）。 */
export const CD_1X_BYTES_PER_SEC = 176_400;

/** DVD 1x 字节率（产品/任务定义 1.385 MB/s；与 10.5 Mbit/s 规格口径略有取整差异）。 */
export const DVD_1X_BYTES_PER_SEC = 1_385_000;

/** BD 1x 字节率（4.5 MB/s = 36 Mbit/s）。 */
export const BD_1X_BYTES_PER_SEC = 4_500_000;

/**
 * UHD BD 1x 字节率（任务/产品定义 18 MB/s = 144 Mbit/s）。
 *
 * ⚠ 这是本任务定义的常量：常见 Blu-ray 1x = 36 Mbit/s，若按同一基准理解，UHD 读速
 * 归一化口径会更低；这里按产品定义使用，真机实测数值可能显示成 2–5x 量级（见报告）。
 */
export const UHD_BD_1X_BYTES_PER_SEC = 18_000_000;

/** 平滑窗口（任务：1–3s 平滑；取 3s 上限，足以吸收事件抖动又不至于明显滞后）。 */
export const RIP_RATE_WINDOW_MS = 3_000;

/** MakeMKV 的变动阈值为 0.05%，大容量光盘的两次有效进度可能相隔数秒。 */
const MAX_SPARSE_INTERVAL_MS = 10_000;

/** 最小采样跨度（<1s 视为样本不足：不显示速度/ETA，避免首秒假值）。 */
export const RIP_RATE_MIN_SPAN_MS = 1_000;

/** 百分比回退判定的容差（事件百分比可能有浮点抖动）。 */
const PERCENT_TOLERANCE = 0.05;

/** 未知/不可用占位符（UI 统一显示 `--`）。 */
export const RIP_RATE_UNKNOWN = "--";

/** 一次速度采样（滚动窗口元素）。 */
export interface RipRateSample {
  /** 采样时间（epoch ms）。 */
  atMs: number;
  /** 整体百分比 0..100。 */
  percent: number;
  /** 已处理字节（无数据为 `null`；BD/DVD 由 percent×total 估算，CD 由帧数换算）。 */
  bytes: number | null;
  /** 自动重抓轮次（R95；变化 = 进度不连续，需要重置窗口）。 */
  round: number | null;
}

/** 逐标题抓取按标题 id 升序提交。MakeMKV 的 all 模式只给整盘进度。 */
export interface RipTitleSizes {
  totalBytes: number | null;
  titleSizes?: readonly number[];
}

export function ripTitleSizes(
  titles: readonly { id: number; sizeBytes: number | null }[],
  selected: ReadonlySet<number> | null,
): RipTitleSizes {
  const chosen = selected === null
    ? titles
    : titles.filter((title) => selected.has(title.id)).sort((a, b) => a.id - b.id);
  if (!chosen.length || (selected !== null && chosen.length !== selected.size)) {
    return { totalBytes: null };
  }
  const sizes: number[] = [];
  for (const { sizeBytes } of chosen) {
    if (sizeBytes === null || !Number.isSafeInteger(sizeBytes) || sizeBytes <= 0) {
      return { totalBytes: null };
    }
    sizes.push(sizeBytes);
  }
  const totalBytes = sizes.reduce((sum, size) => sum + size, 0);
  return selected !== null && sizes.length > 1 ? { totalBytes, titleSizes: sizes } : { totalBytes };
}

/** 计算一次统计的输入（全部来自现有事件/DTO 与本地计时，不新增后端进度主流程）。 */
export interface RipRateInput {
  /** 已解析的媒体类型（`resolveRipMediaKind` 的结果）。 */
  mediaKind: RipMediaKind;
  /** 当前阶段（BD `BdRipPhase` / CD `CdPhase` 协议字符串）。 */
  phase: string;
  /** 是否终态（done/partial/error/cancelled）：终态只保留总耗时。 */
  terminal: boolean;
  /** 当前时间（epoch ms；UI 本地计时 tick）。 */
  nowMs: number;
  /** 任务开始时间（epoch ms；未知为 `null` → 已用时间显示 `--`）。 */
  startedAtMs: number | null;
  /** 整体百分比 0..100。 */
  percent: number;
  /** 自动重抓轮次（可选；缺省 = 0/未知）。 */
  round?: number | null;
  /** CD 已读音频帧（事件/快照；BD/DVD 为 `null`）。 */
  framesRead?: number | null;
  /** CD 计划音频总帧（CD 为 TOC 音频帧；BD/DVD 为 `null`）。 */
  framesTotal?: number | null;
  /** 总字节（BD/DVD 为所选标题 size 之和；CD 缺省时用 framesTotal×2352）。 */
  totalBytes?: number | null;
  /** 明确指定的多标题按个数等分总进度，不能直接乘以所有标题的总大小。 */
  titleSizes?: readonly number[];
  /** 来源直接上报的已处理字节（仅字节计数阶段）。 */
  processedBytes?: number | null;
  /** 终态总耗时毫秒（结果 DTO `elapsedMs`；优先于本地 startedAt 计时）。 */
  terminalElapsedMs?: number | null;
  /** 是否处于停滞（HK/通用）：停滞期间冻结速度/ETA 并显示说明。 */
  stalled?: boolean;
}

/** 一次统计结果（`null` 字段 = 未知，UI 显示 `--` 或阶段说明）。 */
export interface RipRateStats {
  /** 已用时间（秒）；无开始时间/无数据为 `null`。 */
  elapsedSeconds: number | null;
  /** 平滑后的速度（B/s）；样本不足/非可测阶段为 `null`。 */
  speedBytesPerSec: number | null;
  /** 速度倍速（相对对应媒体 1x）；媒体未知时为 `null`。 */
  speedX: number | null;
  /** 剩余时间（秒）；恒 ≥0；样本不足/无速率/非可测阶段为 `null`。 */
  etaSeconds: number | null;
  /** 整体百分比速率（%/s；无字节时的 ETA 兜底；样本不足为 `null`）。 */
  percentPerSec: number | null;
  /** 已处理字节（估算或事件换算；未知为 `null`）。 */
  processedBytes: number | null;
  /** 总字节（未知为 `null`）。 */
  totalBytes: number | null;
  /** 当前是否属于可显示速度的阶段（reading/ripping 且非终态/停滞）。 */
  measurable: boolean;
  /** 非可测阶段的说明（`校验中`/`重试中`/`等待 HK`…；可测/终态为 `null`）。 */
  stageNote: string | null;
}

/** 数值或 null（排除 NaN/Infinity/负值按调用方处理）。 */
function finiteOrNull(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

/** 正数或 null（0 视为未知，避免 0 总字节导致除零/假 ETA）。 */
function positiveOrNull(value: number | null | undefined): number | null {
  const finite = finiteOrNull(value);
  return finite !== null && finite > 0 ? finite : null;
}

/** 非负数或 null。 */
function nonNegativeOrNull(value: number | null | undefined): number | null {
  const finite = finiteOrNull(value);
  return finite !== null && finite >= 0 ? finite : null;
}

/** 百分比钳制 0..100（非法 → 0）。 */
export function clampRipPercent(percent: number | null | undefined): number {
  const finite = finiteOrNull(percent);
  if (finite === null) return 0;
  return Math.min(100, Math.max(0, finite));
}

/** 轮次归一化（缺省/非法 → `null`）。 */
export function normalizeRipRound(round: number | null | undefined): number | null {
  const finite = finiteOrNull(round);
  return finite === null ? null : Math.max(0, Math.trunc(finite));
}

/** 解析 ISO-8601 开始时间（事件/DTO 的 `startedAt`）→ epoch ms；非法/缺省 → `null`。 */
export function parseRipStartedAtMs(iso: string | null | undefined): number | null {
  if (typeof iso !== "string" || iso.trim() === "") return null;
  const parsed = Date.parse(iso);
  return Number.isFinite(parsed) ? parsed : null;
}

/**
 * 解析媒体类型（BD 蓝光按 UHD 启发式细分，用于选择 1x 常量）。
 *
 * @param mediaKind `DiscTitlesDto.disc.mediaKind`（`cd`/`dvd`/`blu_ray`/`unknown`）
 * @param uhd 前端 UHD 启发式（`looksLikeUhd`；只用于速度倍速口径，不是权威判型）
 */
export function resolveRipMediaKind(
  mediaKind: string | null | undefined,
  uhd = false,
): RipMediaKind {
  switch (mediaKind) {
    case "cd":
      return "cd";
    case "dvd":
      return "dvd";
    case "blu_ray":
      return uhd ? "uhd_blu_ray" : "blu_ray";
    case "uhd_blu_ray":
    case "uhdBluRay":
      return "uhd_blu_ray";
    default:
      return "unknown";
  }
}

/** 媒体 1x 字节率（未知媒体 → `null`；不做猜测）。 */
export function ripBytesPer1x(mediaKind: RipMediaKind | string | null | undefined): number | null {
  switch (mediaKind) {
    case "cd":
      return CD_1X_BYTES_PER_SEC;
    case "dvd":
      return DVD_1X_BYTES_PER_SEC;
    case "blu_ray":
      return BD_1X_BYTES_PER_SEC;
    case "uhd_blu_ray":
      return UHD_BD_1X_BYTES_PER_SEC;
    default:
      return null;
  }
}

/** 当前阶段是否可测速（CD 仅 reading；BD/DVD ripping/titleDone 视为同一读数据流）。 */
export function isRipMeasurablePhase(
  mediaKind: RipMediaKind | string | null | undefined,
  phase: string,
): boolean {
  if (mediaKind === "cd") return phase === "reading";
  return phase === "ripping" || phase === "titleDone";
}

/**
 * 非可测阶段的说明（避免把「校验/编码/重试」显示成错误速度）。
 *
 * 可测阶段/终态返回 `null`（终态由 UI 单独处理，只保留总耗时）。
 */
export function ripRateStageNote(
  mediaKind: RipMediaKind | string | null | undefined,
  phase: string,
): string | null {
  if (isRipMeasurablePhase(mediaKind, phase)) return null;
  if (mediaKind === "cd") {
    switch (phase) {
      case "probing":
        return tr("准备中");
      case "htoa":
        return tr("HTOA 判定");
      case "encoding":
        return tr("编码中");
      case "verifying":
        return tr("校验中");
      case "writing":
        return tr("写入中");
      default:
        return tr("处理中");
    }
  }
  switch (phase) {
    case "starting":
      return tr("准备中");
    case "hk":
      return tr("等待 HK");
    case "warning":
      return tr("等待中");
    case "retry":
    case "retrying":
      return tr("重试中");
    case "hashing":
      return tr("校验中");
    default:
      return tr("处理中");
  }
}

/**
 * 已处理/总字节估算。
 *
 * - CD：优先 `framesRead/framesTotal` × 2352（事件原始数据；不用整体 percent 反推，
 *   因为 CD 整体 percent 跨读盘/编码/校验多个阶段，非线性）；
 * - BD/DVD：以机器人进度估算。显式多选时先还原当前标题的位置，避免短花絮拉高读速；
 * - 任何未知 → `null`（UI 显示 `--`，绝不伪造）。
 */
export function estimateRipBytes(
  input: Pick<
    RipRateInput,
    "mediaKind" | "percent" | "framesRead" | "framesTotal" | "totalBytes" | "titleSizes" | "processedBytes"
  >,
): { totalBytes: number | null; processedBytes: number | null } {
  let totalBytes = positiveOrNull(input.totalBytes);
  let processedBytes: number | null = null;
  if (input.mediaKind === "cd") {
    const framesTotal = positiveOrNull(input.framesTotal);
    if (framesTotal !== null) totalBytes = framesTotal * CD_AUDIO_FRAME_BYTES;
    const framesRead = nonNegativeOrNull(input.framesRead);
    if (framesRead !== null) processedBytes = framesRead * CD_AUDIO_FRAME_BYTES;
  } else if (input.processedBytes != null) {
    processedBytes = nonNegativeOrNull(input.processedBytes);
  } else if (totalBytes !== null) {
    const fraction = clampRipPercent(input.percent) / 100;
    const sizes = input.titleSizes;
    if (sizes?.length) {
      // 与 makemkv/rip.rs 的 (已完成标题数 + 当前标题进度) / 标题数 对应。
      const position = fraction * sizes.length;
      processedBytes = sizes.reduce((sum, size, i) =>
        sum + size * Math.min(1, Math.max(0, position - i)), 0);
    } else {
      processedBytes = fraction * totalBytes;
    }
  }
  if (totalBytes !== null && processedBytes !== null) {
    processedBytes = Math.min(processedBytes, totalBytes);
  }
  return { totalBytes, processedBytes };
}

/** 由输入生成一条采样（hook 滚动窗口用；纯函数）。 */
export function makeRipRateSample(
  input: RipRateInput,
  processedBytes = estimateRipBytes(input).processedBytes,
): RipRateSample {
  return {
    atMs: input.nowMs,
    percent: clampRipPercent(input.percent),
    bytes: processedBytes,
    round: normalizeRipRound(input.round),
  };
}

/** 两个采样之间是否连续（百分比不倒退、轮次不变、已处理字节不倒退）。 */
function samplesAreContinuous(previous: RipRateSample, next: RipRateSample): boolean {
  if (next.percent + PERCENT_TOLERANCE < previous.percent) return false;
  if (previous.round !== next.round) return false;
  if (
    previous.bytes !== null &&
    next.bytes !== null &&
    next.bytes + 1 < previous.bytes
  ) {
    return false;
  }
  return true;
}

/**
 * 追加采样并维护滚动窗口（纯函数，返回新数组）。
 *
 * 不连续（百分比回退/重抓轮次变化/字节回退）→ 丢弃旧采样，只保留当前采样
 * （速度/ETA 冻结到重新攒够 1s 样本，避免负 ETA/假速度）。
 */
export function pushRipRateSample(
  history: readonly RipRateSample[],
  sample: RipRateSample,
  windowMs: number = RIP_RATE_WINDOW_MS,
): RipRateSample[] {
  if (!Number.isFinite(sample.atMs)) return [...history];
  const windowStart = sample.atMs - Math.max(1_000, windowMs);
  const pruned = history.filter(
    (entry) =>
      Number.isFinite(entry.atMs) &&
      entry.atMs >= windowStart &&
      entry.atMs <= sample.atMs,
  );
  const previous = pruned.length === 0 ? null : pruned[pruned.length - 1];
  if (previous !== null && !samplesAreContinuous(previous, sample)) return [sample];
  // 同一时刻/同一状态重复采样（StrictMode 双调用/同一 tick）：保留最后一条，避免重复。
  if (
    previous !== null &&
    previous.atMs === sample.atMs &&
    previous.percent === sample.percent &&
    previous.round === sample.round &&
    previous.bytes === sample.bytes
  ) {
    return [...pruned.slice(0, -1), sample];
  }
  return [...pruned, sample];
}

/** 已用时间（秒；终态优先用结果 `elapsedMs`，否则 startedAt 本地计时）。 */
function elapsedFromInput(input: RipRateInput): number | null {
  if (input.terminal) {
    const terminalMs = nonNegativeOrNull(input.terminalElapsedMs);
    if (terminalMs !== null) return terminalMs / 1000;
  }
  const startedAt = finiteOrNull(input.startedAtMs);
  if (startedAt === null) return null;
  if (!Number.isFinite(input.nowMs)) return null;
  return Math.max(0, (input.nowMs - startedAt) / 1000);
}

/**
 * 计算一次速度统计（滚动窗口平滑；无副作用）。
 *
 * @param input 当前阶段/百分比/字节数据与本地时间
 * @param history 之前的采样（`pushRipRateSample` 维护；函数内部会再做一次连续性裁剪，
 *                因此调用方即使忘记重置也不会用回退前的样本算出负速度）
 */
export function computeRipRate(
  input: RipRateInput,
  history: readonly RipRateSample[] = [],
  windowMs = RIP_RATE_WINDOW_MS,
): RipRateStats {
  const elapsedSeconds = elapsedFromInput(input);
  const { totalBytes, processedBytes } = estimateRipBytes(input);
  const stalled = input.stalled === true;
  const measurable =
    !input.terminal && !stalled && isRipMeasurablePhase(input.mediaKind, input.phase);
  const stageNote = input.terminal
    ? null
    : stalled
      ? tr("停滞中")
      : ripRateStageNote(input.mediaKind, input.phase);
  const stats: RipRateStats = {
    elapsedSeconds,
    speedBytesPerSec: null,
    speedX: null,
    etaSeconds: null,
    percentPerSec: null,
    processedBytes,
    totalBytes,
    measurable,
    stageNote,
  };
  if (!measurable) return stats;

  const current = makeRipRateSample(input, processedBytes);
  // 只保留窗口内、且与当前采样连续的尾部样本（不连续的历史一律丢弃）。
  const windowStart = input.nowMs - windowMs;
  const candidates = history
    .filter(
      (entry) =>
        Number.isFinite(entry.atMs) &&
        entry.atMs >= windowStart &&
        entry.atMs <= input.nowMs,
    )
    .sort((left, right) => left.atMs - right.atMs);
  let segmentStart = 0;
  for (let index = 1; index < candidates.length; index += 1) {
    if (!samplesAreContinuous(candidates[index - 1], candidates[index])) {
      segmentStart = index;
    }
  }
  if (candidates.length > 0 && !samplesAreContinuous(candidates[candidates.length - 1], current)) {
    segmentStart = candidates.length;
  }
  const segment = [...candidates.slice(segmentStart), current];
  if (segment.length < 2) return stats;
  const anchor = segment[0];
  const spanMs = current.atMs - anchor.atMs;
  if (!Number.isFinite(spanMs) || spanMs < RIP_RATE_MIN_SPAN_MS) return stats;
  const spanSeconds = spanMs / 1000;

  if (current.bytes !== null && anchor.bytes !== null && current.bytes >= anchor.bytes) {
    const rate = (current.bytes - anchor.bytes) / spanSeconds;
    if (Number.isFinite(rate) && rate > 0) {
      stats.speedBytesPerSec = rate;
      const oneX = ripBytesPer1x(input.mediaKind);
      if (oneX !== null && Number.isFinite(rate / oneX)) {
        stats.speedX = rate / oneX;
      }
    }
  }
  if (current.percent >= anchor.percent) {
    const percentRate = (current.percent - anchor.percent) / spanSeconds;
    if (Number.isFinite(percentRate) && percentRate >= 0) {
      stats.percentPerSec = percentRate;
    }
  }

  const remainingBytes =
    stats.speedBytesPerSec !== null && totalBytes !== null && processedBytes !== null
      ? Math.max(0, totalBytes - processedBytes)
      : null;
  if (
    remainingBytes !== null &&
    stats.speedBytesPerSec !== null &&
    stats.speedBytesPerSec > 0
  ) {
    stats.etaSeconds = remainingBytes / stats.speedBytesPerSec;
  } else if (stats.percentPerSec !== null && stats.percentPerSec > 0) {
    stats.etaSeconds = Math.max(0, (100 - current.percent) / stats.percentPerSec);
  } else if (clampRipPercent(input.percent) >= 100) {
    stats.etaSeconds = 0;
  }
  if (stats.etaSeconds !== null) {
    const finiteEta = finiteOrNull(stats.etaSeconds);
    stats.etaSeconds = finiteEta === null ? null : Math.max(0, finiteEta);
  }
  return stats;
}

export interface RipRateWindow {
  samples: readonly RipRateSample[];
  stats: RipRateStats;
}

/**
 * 只有本任务的进度变动才构成新样本。其它光驱的事件、切页和 UI 时钟只能更新耗时。
 * 静默超过窗口时隐藏旧读速。稀疏的有效读数只用最近一对求区间均速，长时间断流重新采样。
 */
export function advanceRipRate(
  input: RipRateInput,
  previous?: RipRateWindow,
): RipRateWindow {
  if (input.terminal || input.stalled || !isRipMeasurablePhase(input.mediaKind, input.phase)) {
    return { samples: [], stats: computeRipRate(input) };
  }
  const { totalBytes, processedBytes } = estimateRipBytes(input);
  const sample = makeRipRateSample(input, processedBytes);
  const last = previous?.samples[previous.samples.length - 1];
  const sameBasis = last !== undefined &&
    previous?.stats.totalBytes === totalBytes &&
    (last.bytes === null) === (sample.bytes === null) && sample.atMs >= last.atMs;
  if (sameBasis && previous && last.round === sample.round &&
      last.percent === sample.percent && last.bytes === sample.bytes) {
    if (sample.atMs - last.atMs > RIP_RATE_WINDOW_MS) {
      return { samples: [last], stats: computeRipRate(input) };
    }
    return {
      samples: previous.samples,
      stats: { ...previous.stats, elapsedSeconds: elapsedFromInput(input) },
    };
  }
  // 例如 90 GB 的盘以 9 MB/s 读取时，0.05% 对应约 5 秒。不能用定时器伪造中间样本。
  const interval = last ? sample.atMs - last.atMs : 0;
  const sparse = input.mediaKind !== "cd" && input.processedBytes == null &&
    interval > RIP_RATE_WINDOW_MS && interval <= MAX_SPARSE_INTERVAL_MS;
  const windowMs = sparse ? interval : RIP_RATE_WINDOW_MS;
  const history = sameBasis && previous ? previous.samples : [];
  const samples = pushRipRateSample(history, sample, windowMs);
  return { samples, stats: computeRipRate(input, samples, windowMs) };
}

/* ─── 展示格式化（UI/单测共用，保证两面板文案一致）──────────────────────── */

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

/** 秒数 → `mm:ss`（≥1h 为 `h:mm:ss`）；未知/非法 → `--`。 */
export function formatRipDuration(seconds: number | null | undefined): string {
  const finite = finiteOrNull(seconds);
  if (finite === null || finite < 0) return RIP_RATE_UNKNOWN;
  const total = Math.round(finite);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (hours > 0) return `${hours}:${pad2(minutes)}:${pad2(secs)}`;
  return `${pad2(minutes)}:${pad2(secs)}`;
}

/** 倍速 → `1.8x`；未知/非法 → `--`。 */
export function formatRipSpeedX(speedX: number | null | undefined): string {
  const finite = finiteOrNull(speedX);
  if (finite === null || finite < 0) return RIP_RATE_UNKNOWN;
  return `${finite.toFixed(1)}x`;
}

/** 字节率 → `23.4 MB/s`（十进制 MB）；未知/非法 → `--`。 */
export function formatRipMBps(bytesPerSec: number | null | undefined): string {
  const finite = finiteOrNull(bytesPerSec);
  if (finite === null || finite < 0) return RIP_RATE_UNKNOWN;
  return `${(finite / 1_000_000).toFixed(1)} MB/s`;
}

/** 剩余时间 → `03:40`；未知 → `--`。 */
export function formatRipEta(seconds: number | null | undefined): string {
  return formatRipDuration(seconds);
}

/** UI 一行统计的展示模型（`RipRateStatsLine` 直接渲染 `parts`）。 */
export interface RipRateDisplay {
  /** `live`（速度+已用+剩余）/ `stage`（阶段说明+已用）/ `terminal`（仅已用）。 */
  kind: "live" | "stage" | "terminal";
  /** 非可测阶段的说明（live/terminal 为 `null`）。 */
  stageNote: string | null;
  /** 以 ` · ` 分隔的各段（逐段渲染，便于窄窗换行）。 */
  parts: string[];
  /** 整行文本（`aria-label`/日志用）。 */
  text: string;
}

/**
 * 生成紧凑统计行：
 * - 可测阶段：`1.8x · 23.4 MB/s · 已用 02:15 · 剩余 03:40`；
 * - 校验/重试/编码/HK/停滞：`校验中 · 已用 02:15`（不显示错误速度）；
 * - 终态：`已用 02:15`（只保留总耗时）。
 */
export function describeRipRate(stats: RipRateStats, terminal: boolean): RipRateDisplay {
  const elapsed = tr("已用 {0}", formatRipDuration(stats.elapsedSeconds));
  if (terminal) {
    return { kind: "terminal", stageNote: null, parts: [elapsed], text: elapsed };
  }
  if (stats.stageNote !== null) {
    const parts = [stats.stageNote, elapsed];
    return {
      kind: "stage",
      stageNote: stats.stageNote,
      parts,
      text: parts.join(" · "),
    };
  }
  const parts = [
    formatRipSpeedX(stats.speedX),
    formatRipMBps(stats.speedBytesPerSec),
    elapsed,
    tr("剩余 {0}", formatRipEta(stats.etaSeconds)),
  ];
  return { kind: "live", stageNote: null, parts, text: parts.join(" · ") };
}
