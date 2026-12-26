/**
 * 无损分割 MKV 的**纯函数层**：计划 / 合段 / 命名 / 校验 / 错误提示。
 *
 * 设计约束（Wave B）：
 * - **纯函数**：无 React / 无 IPC / 无运行时依赖，可直接用
 *   `node app/src/lib/mkvSplit.test.ts` 单测；
 * - **扫描时间轴只读**：默认按 PlayItem 或章点拆分，手动切点只影响导出范围；
 * - **不静默丢数据**：短 PlayItem 只做「默认不勾选 + 可一键恢复」；末尾 2s 结束标记只影响
 *   切分边界（避免生成 0 秒鬼集），不删除任何用户可见片段；
 * - **合并不伪造连续**：`mergeWithPrev` 只有在两段时间首尾相接时才合并为一个 range，
 *   否则保留多个 range（mkvmerge `parts:` 支持多段无损拼接）。
 */

import { labels, tr } from "../i18n/text.ts";
import { hasOrderedChapterMarks, isChapterScanFor } from "./chapterOcr.ts";
import { MKV_SERVER_TOOL_HINTS } from "./mkvTools.ts";
import type {
  ChapterMarkDto,
  ChapterScanDto,
  DiscGuideMatch,
  MkvSplitRequestDto,
  SplitRangeInputDto,
  SplitSegmentInputDto,
} from "./types.ts";

/* ─── 常量 / 类型 ───────────────────────────────────────────────────────── */

/** 分割模式：多 m2ts Play-All 盘按 PlayItem；单 m2ts 多集动画盘按章节。 */
export type MkvSplitMode = "playitems" | "chapters";

/** 输出命名模板（季号默认 S01；起始集号由 `startEpisode` 决定）。 */
export const MKV_SPLIT_NAMING_PRESETS = ["stem_e", "stem_s01e", "e_only", "number"] as const;
export type MkvSplitNamingPreset = (typeof MKV_SPLIT_NAMING_PRESETS)[number];

/** 短 PlayItem 阈值：30 秒（片头/版权提示/预告/菜单占位）。 */
export const SHORT_PLAYITEM_THRESHOLD_NS = 30_000_000_000;

/** PlayItem 结束与 MPLS 总时长的容差：末段在 500ms 内视为「到 EOF」。 */
export const PLAYITEM_EOF_TOLERANCE_NS = 500_000_000;

/** 片尾结束标记阈值：距片尾不足 2 秒的最后一章不参与分集。 */
export const TRAILING_END_MARK_THRESHOLD_NS = 2_000_000_000;

/** A plan never stores display text. Translate this hint only when rendering. */
export const SHORT_PLAYITEM_SKIP_REASON = "shortPlayItem";
export const SHORT_PLAYITEM_SKIP_HINT =
  "短片段（< 30 秒，疑似版权/过场，可勾选保留）";

/** 一条可勾选/可合并的分割计划段。 */
export interface SplitPlanSegment {
  /** 稳定 id（同一扫描内唯一；UI 用 key，不用于后端）。 */
  id: string;
  /** 是否进入输出（短片段默认 false，可 1 击恢复）。 */
  included: boolean;
  /** PlayItem 模式：并入上一个生效输出（OP + Part A + Part B 合成一集）。 */
  mergeWithPrev: boolean;
  /** 起点（ns，相对扫描时间轴）。 */
  startNs: number;
  /** 终点（ns，相对扫描时间轴）；`null` = 到 EOF。 */
  endNs: number | null;
  /** 时长（ns）。 */
  durationNs: number;
  /** 来源标签：`00001.m2ts` 或 `第 1–5 章`。 */
  sourceLabel: string;
  /** 落入该段的章节数。 */
  chapterCount: number;
  /** 自动跳过原因（`null` = 用户可见/未跳过）。 */
  autoSkippedReason: typeof SHORT_PLAYITEM_SKIP_REASON | null;
  /**
   * 分集标题（`null` = 无标题）。
   *
   * 与 `customFileName` 不同：标题只参与「模板 + 标题」命名，切换命名模板或
   * 起始集号时会自动重算文件名；`customFileName` 则是整名覆盖、优先级最高。
   */
  episodeTitle: string | null;
  /** 用户自定义文件名（`null` = 按命名模板生成）。 */
  customFileName: string | null;
}

/** 一个实际输出 MKV（合并后的结果）。 */
export interface ResolvedSplitOutput {
  /** 0 基输出顺序（仅在生效输出中计数）。 */
  episodeIndex: number;
  /** 展示集号（`startEpisode + episodeIndex`）。 */
  episodeNumber: number;
  /** 分集标题（来自首领段；`null` = 无标题）。 */
  episodeTitle: string | null;
  fileName: string;
  /** 一到多段无损拷贝范围（不连续时保留多个）。 */
  ranges: SplitRangeInputDto[];
  startNs: number;
  endNs: number | null;
  durationNs: number;
  sourceLabels: string[];
  chapterCount: number;
  segmentIds: string[];
}

/** `buildMkvSplitRequest` 入参。 */
export interface BuildMkvSplitRequestInput {
  sourceMkv: string;
  outputDir: string;
  outputs: readonly ResolvedSplitOutput[];
  totalDurationNs?: number | null;
  overwrite?: boolean;
  trueHdPreroll?: boolean;
}

/** `validateSplitPlan` 入参。 */
export interface ValidateSplitPlanInput {
  sourceMkv: string;
  outputDir: string;
  outputs: readonly ResolvedSplitOutput[];
  totalDurationNs?: number | null;
}

/** 分集建议（纯启发式；UI 必须显示为「建议」并允许一键改切点）。 */
export interface AnimeChapterStrideSuggestion {
  chaptersPerEpisode: number;
  episodeCount: number;
  avgDurationNs: number;
  /** 可直接展示的中文推荐文案。 */
  label: string;
}

/* ─── 文件名校验 / 清理 ─────────────────────────────────────────────────── */

/** Windows 文件名禁止字符 + 控制字符。 */
const FILENAME_FORBIDDEN = /[<>:"/\\|?*\u0000-\u001f\u007f]/g;

/** 去掉 Windows 非法字符/控制字符，并清理首尾点与空格。 */
export function sanitizeFileStem(raw: string): string {
  return raw
    .replace(FILENAME_FORBIDDEN, "")
    .replace(/\s+/g, " ")
    .replace(/[ .]+$/u, "")
    .trim();
}

/** 清理文件名并保证 `.mkv` 后缀（大小写统一为小写扩展名）。 */
export function sanitizeFileName(raw: string): string {
  const cleaned = sanitizeFileStem(raw);
  const stem = cleaned.replace(/\.mkv$/iu, "").replace(/[ .]+$/u, "").trim();
  return `${stem === "" ? "untitled" : stem}.mkv`;
}

/* ─── 各集标题批量粘贴 ─────────────────────────────────────────────────── */

/** 集号前缀只接受 1..=500，避免把年份/标题开头的数字误当集号。 */
const MAX_EPISODE_TITLE_LABEL = 500;

/**
 * 行首集号前缀（仅在后面还有标题文本时才剥离）。
 *
 * 覆盖日语 `第1話` / 中文 `第02集` / 季集 `S01E03` / `EP01.` / `E01` /
 * 数字 `01.`、`1、`、`01 -`、`01:`。数字前缀限定 1..=500 且至多 3 位，
 * 因此 `1984`、`2001: A Space Odyssey` 不会被误剥离。
 */
const EPISODE_TITLE_LABEL_PATTERNS: ReadonlyArray<{
  pattern: RegExp;
  maxNumber: number;
}> = [
  { pattern: /^第\s*(\d{1,4})\s*[話话集]\s*[:：、.．\-–—]?\s*/u, maxNumber: 500 },
  { pattern: /^[Ss]\s*\d{1,2}\s*[Ee]\s*(\d{1,4})\s*[:：、.．\-–—]?\s*/u, maxNumber: 500 },
  { pattern: /^[Ee][Pp]\s*(\d{1,4})(?:\s*[:：、.．\-–—]\s*|\s+)/u, maxNumber: 500 },
  { pattern: /^[Ee]\s*(\d{1,4})(?:\s*[:：、.．\-–—]\s*|\s+)/u, maxNumber: 500 },
  { pattern: /^(\d{1,3})\s*[.:：、\-–—]\s*/u, maxNumber: MAX_EPISODE_TITLE_LABEL },
];

/**
 * 解析一行「各集标题」文本 → 可用于文件名的干净标题。
 *
 * - 只在集号前缀**后面还有非空标题**时剥离；`第1話` / `01. ` 这类只有编号的行
 *   原样保留（避免把整行变成空）；
 * - 数字前缀限 1..=500 且至多 3 位：`1984`、`2001: A Space Odyssey` 保持原样；
 * - 最终统一走 {@link sanitizeFileStem}（Windows 禁止字符/控制字符）。
 */
export function parseEpisodeTitleLine(rawLine: string): string {
  const text = rawLine.trim();
  if (text === "") return "";

  const fallback = sanitizeFileStem(text);
  for (const { pattern, maxNumber } of EPISODE_TITLE_LABEL_PATTERNS) {
    const match = pattern.exec(text);
    if (match === null) continue;
    const number = Number.parseInt(match[1] ?? "", 10);
    if (!Number.isFinite(number) || number < 1 || number > maxNumber) continue;
    const rest = text.slice(match[0].length).trim();
    if (rest === "") continue;
    const cleanTitle = sanitizeFileStem(rest);
    if (cleanTitle !== "") return cleanTitle;
  }
  return fallback;
}

/**
 * 生成带分集标题的输出文件名：`${模板基名} - ${标题}.mkv`。
 *
 * - 模板基名来自 {@link formatSplitFileName}（`stem_e` / `stem_s01e` / `e_only` / `number`）；
 * - 标题为空（或清理后为空）→ 回退到不含标题的模板命名；
 * - 标题同样经过 Windows 禁止字符清理。
 */
export function formatSplitFileNameWithTitle(
  preset: MkvSplitNamingPreset,
  stem: string,
  episodeNumber: number,
  episodeTitle: string,
  padWidth = 2,
  season = 1,
): string {
  const cleanTitle = sanitizeFileStem(episodeTitle);
  if (cleanTitle === "") {
    return formatSplitFileName(preset, stem, episodeNumber, padWidth, season);
  }
  const base = formatSplitFileName(preset, stem, episodeNumber, padWidth, season).replace(
    /\.mkv$/u,
    "",
  );
  return `${base} - ${cleanTitle}.mkv`;
}

/**
 * 把「各集标题」文本按输出顺序映射为 `episodeTitle` 补丁（不改切点/时间）。
 *
 * - 按行解析、忽略空行（`skippedEmptyLines` 计数）；
 * - 每个非空标题依次落到第 N 个生效输出的**首领段**（`output.segmentIds[0]`）；
 *   合并 PlayItem 的输出只改首领段，避免同一集出现多个标题；
 * - **同时把 `customFileName` 清为 `null`**：之后切换命名模板（`E01` ↔ `S01E01`）
 *   或改起始集号（`1` → `4`）时，文件名会带着标题自动重算，而不是被旧整名锁死；
 * - 标题少于输出时只命名前面的集，多余输出保持模板命名；
 * - 命名在 {@link resolveSplitOutputs} 统一计算，`_options` 仅为兼容旧调用保留。
 */
export function applyEpisodeTitleBatch(
  segments: readonly SplitPlanSegment[],
  outputs: readonly ResolvedSplitOutput[],
  rawText: string,
  _options: {
    preset: MkvSplitNamingPreset;
    stem: string;
    startEpisode: number;
  },
): {
  patches: Record<string, { episodeTitle: string; customFileName: null }>;
  appliedCount: number;
  skippedEmptyLines: number;
} {
  const segmentById = new Map(segments.map((segment) => [segment.id, segment]));
  const titles: string[] = [];
  let skippedEmptyLines = 0;

  for (const line of rawText.split(/\r?\n/u)) {
    const title = parseEpisodeTitleLine(line);
    if (title === "") {
      if (line.trim() === "") skippedEmptyLines += 1;
      continue;
    }
    titles.push(title);
  }

  const patches: Record<string, { episodeTitle: string; customFileName: null }> = {};
  let appliedCount = 0;

  for (const output of outputs) {
    const title = titles[appliedCount];
    if (title === undefined) break;
    const leaderId = output.segmentIds[0];
    if (leaderId === undefined) continue;
    if (!segmentById.has(leaderId)) continue;

    patches[leaderId] = { episodeTitle: title, customFileName: null };
    appliedCount += 1;
  }

  return { patches, appliedCount, skippedEmptyLines };
}

/* ─── 在线分集标题（Bangumi / TMDB 纯匹配层）──────────────────────────────── */

/** 在线分集标题语言偏好（仅影响展示/文件名，不改集号）。 */
export type OnlineEpisodeTitleLang = "cn_first" | "orig" | "bilingual";

/** 在线标题匹配方式：按集号（Vol.2 从 E04 起）或按顺序。 */
export type OnlineEpisodeMatchMode = "by_number" | "sequential";

/** 在线来源（Bangumi / TMDB）统一后的最小条目。 */
export interface OnlineEpisodeEntry {
  /** 集号（来自 Bangumi `number` / TMDB `episodeNumber`）。 */
  episodeNumber: number;
  /** 原名/当前语言标题。 */
  title: string;
  /** 中文标题（Bangumi 可能为空；TMDB 已按语言本地化时可为 `null`）。 */
  titleCn?: string | null;
}

/**
 * 按语言偏好格式化单集标题，并统一走 {@link sanitizeFileStem}。
 *
 * - `cn_first`：中文名优先，缺失回退原名；
 * - `orig`：原名优先，缺失回退中文名；
 * - `bilingual`：中/原名都非空且不同 → `中文 (原名)`，否则取非空的一边。
 */
export function formatOnlineEpisodeTitle(
  entry: OnlineEpisodeEntry,
  lang: OnlineEpisodeTitleLang,
): string {
  const original = sanitizeFileStem(entry.title ?? "");
  const chinese = sanitizeFileStem(entry.titleCn ?? "");

  let text: string;
  switch (lang) {
    case "orig":
      text = original !== "" ? original : chinese;
      break;
    case "bilingual":
      if (chinese !== "" && original !== "" && chinese !== original) {
        text = `${chinese} (${original})`;
      } else {
        text = chinese !== "" ? chinese : original;
      }
      break;
    case "cn_first":
    default:
      text = chinese !== "" ? chinese : original;
      break;
  }
  return sanitizeFileStem(text);
}

/** 返回唯一的正整数集号，重复编号保留 null，避免把特别篇或重号当正片。 */
export function uniqueEpisodeNumbers<T extends OnlineEpisodeEntry>(entries: readonly T[]): Map<number, T | null> {
  const indexed = new Map<number, T | null>();
  for (const entry of entries) {
    const n = entry.episodeNumber;
    if (Number.isSafeInteger(n) && n > 0) indexed.set(n, indexed.has(n) ? null : entry);
  }
  return indexed;
}

/**
 * 把在线各集标题匹配为 `episodeTitle` 补丁（纯函数，不发网络请求）。
 *
 * - `by_number`（默认）：用**输出集号**匹配来源集号——动画 BD Vol.2 从 E04
 *   开始时，`episodes` 里 1..28 集会被正确映射为 E04/E05/E06，而不是错拿前 3 集；
 * - `sequential`：把 `episodes[0..N]` 按顺序填到 `outputs[0..N]`；
 * - 每条补丁同时把 `customFileName` 清为 `null`，保证模板/起始集号变化后文件名自动重算；
 * - 只返回预览与补丁，绝不动切点/时间。
 */
export function matchOnlineEpisodeTitles(
  outputs: readonly ResolvedSplitOutput[],
  episodes: readonly OnlineEpisodeEntry[],
  options: { matchMode: OnlineEpisodeMatchMode; lang: OnlineEpisodeTitleLang },
): {
  patches: Record<string, { episodeTitle: string; customFileName: null }>;
  matchedCount: number;
  preview: Array<{ episodeNumber: number; matchedTitle: string | null }>;
} {
  const patches: Record<string, { episodeTitle: string; customFileName: null }> = {};
  const preview: Array<{ episodeNumber: number; matchedTitle: string | null }> = [];

  const byNumber = uniqueEpisodeNumbers(episodes);

  let matchedCount = 0;
  outputs.forEach((output, index) => {
    const entry =
      options.matchMode === "sequential"
        ? episodes[index]
        : byNumber.get(Math.max(0, toFiniteInt(output.episodeNumber, 0)));
    const formatted = entry == null ? "" : formatOnlineEpisodeTitle(entry, options.lang);
    const matchedTitle = formatted === "" ? null : formatted;
    preview.push({ episodeNumber: output.episodeNumber, matchedTitle });
    if (matchedTitle === null) return;

    const leaderId = output.segmentIds[0];
    if (leaderId === undefined) return;
    patches[leaderId] = { episodeTitle: matchedTitle, customFileName: null };
    matchedCount += 1;
  });

  return { patches, matchedCount, preview };
}

/* ─── 路径 ─────────────────────────────────────────────────────────────── */

/** 取父目录（Windows/UNC/Unix 路径；无目录返回空串）。 */
export function parentDirOfPath(filePath: string): string {
  const trimmed = filePath.trim();
  if (trimmed === "") return "";
  const cleaned = trimmed.replace(/[\\/]+$/u, "");
  const separator = Math.max(cleaned.lastIndexOf("\\"), cleaned.lastIndexOf("/"));
  if (separator < 0) return "";
  const dir = cleaned.slice(0, separator);
  if (dir === "") {
    const first = cleaned.charAt(0);
    return first === "\\" || first === "/" ? first : "";
  }
  if (/^[A-Za-z]:$/u.test(dir)) return `${dir}\\`;
  return dir;
}

/** 取 MKV 文件名主干（去目录与 `.mkv` 扩展名；大小写不敏感）。 */
export function stemOfMkvPath(filePath: string): string {
  const fileName = filePath.trim().split(/[\\/]/u).pop() ?? "";
  return fileName.replace(/\.mkv$/iu, "").trim();
}

/* ─── 命名 ─────────────────────────────────────────────────────────────── */

function toFiniteInt(value: number, fallback: number): number {
  return Number.isFinite(value) ? Math.trunc(value) : fallback;
}

/**
 * 生成输出文件名。
 *
 * - `number` → `01.mkv`（纯编号，可用于曲目或任意章节）
 * - `stem_e` → `stem - E01.mkv`
 * - `stem_s01e` → `stem - S01E01.mkv`
 * - `e_only` → `E01.mkv`
 *
 * 集号补零宽度为 `Math.max(2, padWidth)`；非法/负集号按 1 处理。
 */
export function formatSplitFileName(
  preset: MkvSplitNamingPreset,
  stem: string,
  episodeNumber: number,
  padWidth = 2,
  season = 1,
): string {
  const width = Math.max(2, toFiniteInt(padWidth, 2));
  const episode = Math.max(0, toFiniteInt(episodeNumber, 1));
  const number = String(episode).padStart(width, "0");
  const cleanStem = sanitizeFileStem(stem) || "untitled";
  switch (preset) {
    case "stem_s01e":
      return `${cleanStem} - S${String(Math.max(0, toFiniteInt(season, 1))).padStart(2, "0")}E${number}.mkv`;
    case "number":
      return `${number}.mkv`;
    case "e_only":
      return `E${number}.mkv`;
    case "stem_e":
    default:
      return `${cleanStem} - E${number}.mkv`;
  }
}

/* ─── 时长 / 时间格式化（仅展示；不参与任何推断）────────────────────────── */

function splitTimeParts(ns: number): {
  totalMs: number;
  hours: number;
  minutes: number;
  seconds: number;
  millis: number;
} | null {
  if (!Number.isFinite(ns) || ns < 0) return null;
  const totalMs = Math.floor(ns / 1_000_000);
  const millis = totalMs % 1000;
  const totalSeconds = Math.floor(totalMs / 1000);
  const seconds = totalSeconds % 60;
  const totalMinutes = Math.floor(totalSeconds / 60);
  const minutes = totalMinutes % 60;
  const hours = Math.floor(totalMinutes / 60);
  return { totalMs, hours, minutes, seconds, millis };
}

/** `ns → h:mm:ss.mmm`（与章节卡同口径；非法值 `—`）。 */
export function formatSplitTimestamp(ns: number): string {
  const parts = splitTimeParts(ns);
  if (parts === null) return "—";
  return `${parts.hours}:${String(parts.minutes).padStart(2, "0")}:${String(
    parts.seconds,
  ).padStart(2, "0")}.${String(parts.millis).padStart(3, "0")}`;
}

/** `ns → h:mm:ss`（吸底时长摘要；非法值 `—`）。 */
export function formatSplitClock(ns: number): string {
  const parts = splitTimeParts(ns);
  if (parts === null) return "—";
  return `${parts.hours}:${String(parts.minutes).padStart(2, "0")}:${String(
    parts.seconds,
  ).padStart(2, "0")}`;
}

/** `ns → m:ss`（<1h）或 `h:mm:ss`（≥1h）；用于推荐文案/表格时长。 */
export function formatSplitDuration(ns: number): string {
  const parts = splitTimeParts(ns);
  if (parts === null) return "—";
  if (parts.hours > 0) {
    return `${parts.hours}:${String(parts.minutes).padStart(2, "0")}:${String(
      parts.seconds,
    ).padStart(2, "0")}`;
  }
  return `${parts.minutes}:${String(parts.seconds).padStart(2, "0")}`;
}

/* ─── 模式选择 ─────────────────────────────────────────────────────────── */

/**
 * 默认模式：≥2 个 PlayItem（多 m2ts Play-All）→ `playitems`；否则 `chapters`。
 *
 * 单 m2ts 的动画 BD 通常只有一个 PlayItem、但有很多章节 → 必须走章节模式。
 */
export function chooseDefaultSplitMode(scan: ChapterScanDto): MkvSplitMode {
  return scan.playitems.length > 1 ? "playitems" : "chapters";
}

/* ─── 片尾结束标记 ─────────────────────────────────────────────────────── */

/**
 * 有效章节（忽略末尾距片尾 ≤2s 的结束标记）。
 *
 * 保留原数组顺序/索引；只在「>1 章 + 末章确实紧贴片尾」时裁掉最后一项，
 * 避免生成 0 秒的 ghost 集。
 */
export function effectiveChapterMarks(scan: ChapterScanDto): ChapterMarkDto[] {
  const chapters = scan.chapters;
  if (chapters.length <= 1) return chapters;
  const last = chapters[chapters.length - 1];
  const total = scan.totalDurationNs;
  if (
    Number.isFinite(total) &&
    total >= last.startNs &&
    total - last.startNs <= TRAILING_END_MARK_THRESHOLD_NS
  ) {
    return chapters.slice(0, -1);
  }
  return chapters;
}

/** 有效章节数（供 UI 展示；忽略末尾结束标记）。 */
export function countEffectiveChapters(scan: ChapterScanDto): number {
  return effectiveChapterMarks(scan).length;
}

/* ─── PlayItem 计划 ─────────────────────────────────────────────────────── */

function clipSourceLabel(clipId: string, index: number): string {
  const text = clipId.trim();
  if (text === "") return tr("片段 {0}", index + 1);
  return /\.[A-Za-z0-9]{1,6}$/u.test(text) ? text : `${text}.m2ts`;
}

function chaptersInside(
  chapters: readonly ChapterMarkDto[],
  startNs: number,
  endNs: number | null,
): number {
  let count = 0;
  for (const chapter of chapters) {
    if (chapter.startNs < startNs) continue;
    if (endNs !== null && chapter.startNs >= endNs) continue;
    count += 1;
  }
  return count;
}

/**
 * 把 MPLS PlayItem 映射为可勾选计划段。
 *
 * - `endNs = start + duration`；最后一个 PlayItem 在 500ms 容差内贴片尾时用 `null`（到 EOF）；
 * - **只有在至少一个 PlayItem ≥30s 时**，短于 30s 的片段才默认不勾选；
 *   全部都是短片段时全部保留（避免用户误以为丢内容）；
 * - 章节数按 `[startNs, endNs)` 真实 MPLS mark 计数。
 */
export function buildPlayItemPlan(scan: ChapterScanDto): SplitPlanSegment[] {
  const total = scan.totalDurationNs;
  const hasLongPlayItem = scan.playitems.some(
    (playitem) => playitem.durationNs >= SHORT_PLAYITEM_THRESHOLD_NS,
  );
  const lastIndex = scan.playitems.length - 1;

  return scan.playitems.map((playitem, index) => {
    const startNs = Math.max(0, toFiniteInt(playitem.startNs, 0));
    const durationNs = Math.max(0, toFiniteInt(playitem.durationNs, 0));
    const naiveEnd = startNs + durationNs;
    const endsAtEof =
      index === lastIndex &&
      Number.isFinite(total) &&
      total >= 0 &&
      Math.abs(total - naiveEnd) <= PLAYITEM_EOF_TOLERANCE_NS;
    const endNs = endsAtEof ? null : naiveEnd;
    const autoSkipped =
      hasLongPlayItem && durationNs < SHORT_PLAYITEM_THRESHOLD_NS;

    return {
      id: `pi-${index}`,
      included: !autoSkipped,
      mergeWithPrev: false,
      startNs,
      endNs,
      durationNs,
      sourceLabel: clipSourceLabel(playitem.clipId, index),
      chapterCount: chaptersInside(scan.chapters, startNs, endNs),
      autoSkippedReason: autoSkipped ? SHORT_PLAYITEM_SKIP_REASON : null,
      episodeTitle: null,
      customFileName: null,
    };
  });
}

/* ─── 动画 BD 章节节奏建议 ──────────────────────────────────────────────── */

const MIN_ANIME_EPISODE_NS = 15 * 60_000_000_000;
const MAX_ANIME_EPISODE_NS = 35 * 60_000_000_000;
const MIN_OVA_EPISODE_NS = 40 * 60_000_000_000;
const MAX_OVA_EPISODE_NS = 65 * 60_000_000_000;
const TARGET_ANIME_EPISODE_NS = 24 * 60_000_000_000;

/**
 * 单 PlayItem 多集动画盘的章节节奏建议。
 *
 * 仅评估 `episodeCount = 2..=12` 且章节数能整除的干净分法，每集 **3–8 章**，
 * 平均时长落在 15–35 分钟（常规 TV 动画）或 40–65 分钟（OVA / 双长集）时才算候选；
 * 取平均时长最接近 24 分钟的一档。找不到干净分法返回 `null`，UI 不得硬猜。
 */
export function suggestAnimeChapterStride(
  scan: ChapterScanDto,
): AnimeChapterStrideSuggestion | null {
  const marks = effectiveChapterMarks(scan);
  const chapterCount = marks.length;
  const totalDurationNs = scan.totalDurationNs;
  if (chapterCount < 2) return null;
  if (!Number.isFinite(totalDurationNs) || totalDurationNs <= 0) return null;

  let best: AnimeChapterStrideSuggestion | null = null;
  let bestScore = Number.POSITIVE_INFINITY;

  for (let episodeCount = 2; episodeCount <= 12; episodeCount += 1) {
    if (chapterCount % episodeCount !== 0) continue;
    const chaptersPerEpisode = chapterCount / episodeCount;
    if (chaptersPerEpisode < 3 || chaptersPerEpisode > 8) continue;

    const avgDurationNs = totalDurationNs / episodeCount;
    const classicAnime =
      avgDurationNs >= MIN_ANIME_EPISODE_NS && avgDurationNs <= MAX_ANIME_EPISODE_NS;
    const ovaOrDouble =
      avgDurationNs >= MIN_OVA_EPISODE_NS && avgDurationNs <= MAX_OVA_EPISODE_NS;
    if (!classicAnime && !ovaOrDouble) continue;

    // 只看平均时长会把正片 + 短花絮误报成等长的两集。按实际章点逐集检查。
    const min = classicAnime ? MIN_ANIME_EPISODE_NS : MIN_OVA_EPISODE_NS;
    const max = classicAnime ? MAX_ANIME_EPISODE_NS : MAX_OVA_EPISODE_NS;
    let plausible = true;
    for (let index = 0; index < chapterCount; index += chaptersPerEpisode) {
      const start = index === 0 ? 0 : marks[index].startNs;
      const end = marks[index + chaptersPerEpisode]?.startNs ?? totalDurationNs;
      const duration = end - start;
      if (!Number.isFinite(duration) || duration < min || duration > max) {
        plausible = false;
        break;
      }
    }
    if (!plausible) continue;

    /* 主排序：离 24 分钟最近；微小的章节数偏好只用于同分打破。 */
    const score =
      Math.abs(avgDurationNs - TARGET_ANIME_EPISODE_NS) +
      Math.abs(chaptersPerEpisode - 5) * 1_000_000;
    if (score >= bestScore) continue;

    bestScore = score;
    best = {
      chaptersPerEpisode,
      episodeCount,
      avgDurationNs: Math.round(avgDurationNs),
      label: tr("推荐：每 {0} 章一集（{1} 集 · 约 {2}/集）", chaptersPerEpisode, episodeCount, formatSplitDuration(
        avgDurationNs,
      )),
    };
  }

  return best;
}

/** 盘表给出明确连播范围时才能建议编号。分集切点须另由当前扫描结果佐证。 */
export function guideEpisodeRange(guide: DiscGuideMatch | null) {
  if (!guide) return null;
  const { season, episode, endEpisode } = guide;
  // 与离线盘表的 Episode 范围校验一致。仅名称含有集号的花絮不参与。
  if (guide.kind !== "Episode" ||
      episode === null || !Number.isSafeInteger(episode) || episode < 1 ||
      endEpisode === null || !Number.isSafeInteger(endEpisode) || endEpisode <= episode ||
      endEpisode > 9999 || endEpisode - episode > 256 ||
      season === null || !Number.isSafeInteger(season) || season < 0 || season > 9999) return null;
  return { season, episode, endEpisode, count: endEpisode - episode + 1 };
}

/**
 * 必须刚好每集相同章数，且真实章点分出的每集时长都在平均值的 ±15% 内。
 * 不取整章号，不按估算时长补切点，不使用盘表内的文字推算时间。
 */
export function suggestGuideChapterCuts(scan: ChapterScanDto, guide: DiscGuideMatch | null): number[] | null {
  const range = guideEpisodeRange(guide);
  if (!guide || !range || !isChapterScanFor(scan, scan.source, null) ||
      (guide.chapterNames.length && guide.chapterNames.length !== scan.chapters.length) ||
      !hasOrderedChapterMarks(scan)) return null;
  const marks = effectiveChapterMarks(scan);
  if (marks.length < range.count || marks.length % range.count !== 0 ||
      marks[marks.length - 1].startNs >= scan.totalDurationNs) return null;
  const stride = marks.length / range.count;
  const firstStart = scan.timestampSource === "mkv" ? 0 : marks[0].startNs;
  const average = (scan.totalDurationNs - firstStart) / range.count;
  const cuts: number[] = [];
  for (let i = 0; i < marks.length; i += stride) {
    const end = marks[i + stride]?.startNs ?? scan.totalDurationNs;
    const duration = end - (i === 0 ? firstStart : marks[i].startNs);
    if (duration <= TRAILING_END_MARK_THRESHOLD_NS || Math.abs(duration - average) > average * 0.15) return null;
    if (i !== 0) cuts.push(i);
  }
  return cuts;
}

/* ─── 切点计算 ─────────────────────────────────────────────────────────── */

/** 每 N 章一集 → 新集起始章节下标（0 基，不含 0）。`15/5 → [5, 10]`。 */
export function computeUniformChapterCuts(
  chapterCount: number,
  chaptersPerEpisode: number,
): number[] {
  const total = Math.max(0, toFiniteInt(chapterCount, 0));
  const perEpisode = toFiniteInt(chaptersPerEpisode, 0);
  if (total <= 1 || perEpisode <= 0) return [];
  const cuts: number[] = [];
  for (let index = perEpisode; index < total; index += perEpisode) {
    cuts.push(index);
  }
  return cuts;
}

/** 把 N 章均分为 M 集 → 新集起始章节下标（0 基，不含 0）。`15/3 → [5, 10]`。 */
export function computeEpisodeCountCuts(
  chapterCount: number,
  episodeCount: number,
): number[] {
  const total = Math.max(0, toFiniteInt(chapterCount, 0));
  const episodes = Math.max(1, toFiniteInt(episodeCount, 1));
  if (total <= 1 || episodes <= 1) return [];
  const cuts: number[] = [];
  for (let part = 1; part < episodes; part += 1) {
    const cut = Math.round((part * total) / episodes);
    if (cut <= 0 || cut >= total) continue;
    if (cuts.length > 0 && cuts[cuts.length - 1] === cut) continue;
    cuts.push(cut);
  }
  return cuts;
}

/* ─── 章节计划 ─────────────────────────────────────────────────────────── */

function chapterRangeLabel(startIndex: number, endIndexExclusive: number): string {
  const first = startIndex + 1;
  if (endIndexExclusive - startIndex <= 1) return tr("第 {0} 章", first);
  return tr("第 {0}–{1} 章", first, endIndexExclusive);
}

/**
 * 按章节切点生成连续计划段。
 *
 * - 末尾距片尾 ≤2s 的结束标记不参与分集（不会生成 ghost 0 秒末集）；
 * - 切点会排序、去重、剔除 `0`/越界值；
 * - 最后一段 `endNs = null`（EOF），但展示时长仍按扫描总时长计算。
 */
export function buildChapterCutPlan(
  scan: ChapterScanDto,
  cutStartIndices: readonly number[],
): SplitPlanSegment[] {
  const chapters = effectiveChapterMarks(scan);
  const chapterCount = chapters.length;
  if (chapterCount === 0) return [];

  const cutSet = new Set<number>();
  for (const raw of cutStartIndices) {
    if (!Number.isFinite(raw)) continue;
    const cut = Math.trunc(raw);
    if (cut > 0 && cut < chapterCount) cutSet.add(cut);
  }
  const cuts = Array.from(cutSet).sort((left, right) => left - right);
  const boundaries = [0, ...cuts, chapterCount];

  const totalDurationNs = Number.isFinite(scan.totalDurationNs)
    ? Math.max(0, Math.trunc(scan.totalDurationNs))
    : 0;
  const segments: SplitPlanSegment[] = [];

  for (let boundary = 0; boundary < boundaries.length - 1; boundary += 1) {
    const startChapter = boundaries[boundary];
    const endChapter = boundaries[boundary + 1];
    // MKV 第一章可能晚于文件起点。首段保留这段片头，避免未设切点就导出缺头的整片。
    const startNs = startChapter === 0 && scan.timestampSource === "mkv"
      ? 0 : Math.max(0, toFiniteInt(chapters[startChapter].startNs, 0));
    const nextStartNs =
      endChapter < chapterCount
        ? Math.max(0, toFiniteInt(chapters[endChapter].startNs, startNs))
        : null;

    let durationNs: number;
    if (nextStartNs !== null) {
      durationNs = Math.max(0, nextStartNs - startNs);
    } else if (totalDurationNs > startNs) {
      durationNs = totalDurationNs - startNs;
    } else {
      durationNs = 0;
      for (let index = startChapter; index < endChapter; index += 1) {
        durationNs += Math.max(0, toFiniteInt(chapters[index].durationNs, 0));
      }
    }

    segments.push({
      id: `ch-${startChapter}`,
      included: true,
      mergeWithPrev: false,
      startNs,
      endNs: nextStartNs,
      durationNs,
      sourceLabel: chapterRangeLabel(startChapter, endChapter),
      chapterCount: endChapter - startChapter,
      autoSkippedReason: null,
      episodeTitle: null,
      customFileName: null,
    });
  }

  return segments;
}

/* ─── 手动拆分（只编辑计划，不修改扫描数据）─────────────────────────────── */

const SECOND_NS = 1_000_000_000;

/** 先拆分整数秒和小数位，避免浮点秒往返损失最后一位纳秒。 */
export function parseManualTime(text: string): number | null {
  const match = /^(?:(\d+):([0-5]\d):([0-5]\d)|(\d+))(?:\.(\d{1,9}))?$/u.exec(text.trim());
  if (!match) return null;
  const [, h, m, s, seconds, fraction = ""] = match;
  const whole = seconds === undefined ? Number(h) * 3600 + Number(m) * 60 + Number(s) : Number(seconds);
  const ns = whole * SECOND_NS + Number(fraction.padEnd(9, "0"));
  return Number.isSafeInteger(ns) ? ns : null;
}

/** 可直接回填编辑框。最少显示毫秒，扫描结果或精确输入的其余有效位全部保留。 */
export function formatManualTime(ns: number): string {
  if (!Number.isSafeInteger(ns) || ns < 0) return "—";
  const fraction = ns % SECOND_NS;
  const whole = (ns - fraction) / SECOND_NS;
  const clock = [Math.floor(whole / 3600), Math.floor(whole / 60) % 60, whole % 60]
    .map((value) => String(value).padStart(2, "0")).join(":");
  return clock + "." + String(fraction).padStart(9, "0").replace(/0+$/u, "").padEnd(3, "0");
}

/** 每段只保存起点。移动时保留 ID，名称、勾选及合并状态仍由同一份编辑记录提供。 */
export interface ManualSplitStart {
  id: string;
  startNs: number;
  included: boolean;
}

/**
 * 从当前章节/片段方案起步。没有章节时提供一个待切分的整片，不能直接导出。
 * 原方案里未覆盖的片头、空隙和片尾显式列为跳过，不能因切换手动模式而丢失或补入。
 */
export function manualStartsFromPlan(
  plan: readonly SplitPlanSegment[], totalNs: number,
): ManualSplitStart[] {
  if (!Number.isSafeInteger(totalNs) || totalNs <= 1) return [];
  if (!plan.length) return [{ id: "manual-start", startNs: 0, included: true }];
  const starts: ManualSplitStart[] = [];
  let cursor = 0;
  for (const { startNs, endNs, id, included } of plan) {
    const end = endNs ?? totalNs;
    if (!Number.isSafeInteger(startNs) || !Number.isSafeInteger(end) ||
        startNs < cursor || end <= startNs || end > totalNs) return [];
    if (startNs > cursor) starts.push({ id: "gap-" + cursor, startNs: cursor, included: false });
    starts.push({ id, startNs, included });
    cursor = end;
  }
  if (cursor < totalNs) starts.push({ id: "gap-" + cursor, startNs: cursor, included: false });
  return starts;
}

/** 只接受严格递增且在扫描时长内的边界，首段固定从零开始，末段固定到 EOF。 */
export function buildManualCutPlan(scan: ChapterScanDto, starts: readonly ManualSplitStart[]): SplitPlanSegment[] {
  const total = scan.totalDurationNs;
  if (!Number.isSafeInteger(total) || starts[0]?.startNs !== 0) return [];
  const chapters = effectiveChapterMarks(scan);
  const segments: SplitPlanSegment[] = [];
  let chapter = 0;
  for (const [index, { id, startNs, included }] of starts.entries()) {
    const endNs = starts[index + 1]?.startNs ?? null;
    const end = endNs ?? total;
    if (!Number.isSafeInteger(startNs) || end <= startNs || end > total) return [];
    const first = chapter;
    while (chapter < chapters.length && chapters[chapter].startNs < end) chapter++;
    segments.push({
      id, startNs, endNs, included, durationNs: end - startNs,
      mergeWithPrev: false, sourceLabel: tr("片段 {0}", index + 1),
      chapterCount: chapter - first, autoSkippedReason: null, episodeTitle: null, customFileName: null,
    });
  }
  return segments;
}

/* ─── 输出解析（过滤 / 合并 / 命名）────────────────────────────────────── */

interface OutputGroup {
  ranges: SplitRangeInputDto[];
  startNs: number;
  endNs: number | null;
  durationNs: number;
  sourceLabels: string[];
  chapterCount: number;
  segmentIds: string[];
  /** 分集标题（首领段优先；用于「模板 + 标题」命名）。 */
  episodeTitle: string | null;
  customFileName: string | null;
}

function copiedRange(startNs: number, endNs: number | null): SplitRangeInputDto {
  return {
    startNs: Math.max(0, toFiniteInt(startNs, 0)),
    endNs: endNs === null ? null : Math.max(0, toFiniteInt(endNs, 0)),
  };
}

/**
 * 把计划段解析为最终输出：
 *
 * - 只保留 `included`；
 * - `mergeWithPrev` 并入上一个输出；相邻（`prev.endNs === cur.startNs`）range 会被
 *   合并成一段，非相邻则保留为多段（不伪造中间内容）；
 * - 文件名优先级：首领段 `customFileName`（整名覆盖）→ 首领段 `episodeTitle`
 *   （`模板 - 标题.mkv`）→ 纯命名模板；
 * - 因此切换 `E01 ↔ S01E01` 或起始集号 `1 → 4` 时，带标题的文件名会自动
 *   重算为 `Frieren - S01E04 - 魂の眠る地.mkv`，标题本身不丢失；
 * - `startEpisode` 决定展示集号（Vol.2 可从 4 开始）。
 */
export function resolveSplitOutputs(
  segments: readonly SplitPlanSegment[],
  options: {
    preset: MkvSplitNamingPreset;
    stem: string;
    startEpisode: number;
    season?: number;
  },
): ResolvedSplitOutput[] {
  const baseEpisode = Math.max(0, toFiniteInt(options.startEpisode, 1));
  const groups: OutputGroup[] = [];

  for (const segment of segments) {
    if (!segment.included) continue;

    const startNs = Math.max(0, toFiniteInt(segment.startNs, 0));
    const endNs =
      segment.endNs === null ? null : Math.max(0, toFiniteInt(segment.endNs, startNs));
    const durationNs = Math.max(0, toFiniteInt(segment.durationNs, 0));

    if (segment.mergeWithPrev && groups.length > 0) {
      const group = groups[groups.length - 1];
      group.segmentIds.push(segment.id);
      group.sourceLabels.push(segment.sourceLabel);
      group.chapterCount += Math.max(0, toFiniteInt(segment.chapterCount, 0));
      group.durationNs += durationNs;
      group.endNs = endNs;
      if (group.customFileName === null) {
        const custom = segment.customFileName?.trim() ?? "";
        if (custom !== "") group.customFileName = custom;
      }
      if (group.episodeTitle === null) {
        const title = segment.episodeTitle?.trim() ?? "";
        if (title !== "") group.episodeTitle = title;
      }

      const lastRange = group.ranges[group.ranges.length - 1];
      if (lastRange.endNs !== null && lastRange.endNs === startNs) {
        lastRange.endNs = endNs;
      } else {
        group.ranges.push(copiedRange(startNs, endNs));
      }
      continue;
    }

    const custom = segment.customFileName?.trim() ?? "";
    const title = segment.episodeTitle?.trim() ?? "";
    groups.push({
      ranges: [copiedRange(startNs, endNs)],
      startNs,
      endNs,
      durationNs,
      sourceLabels: [segment.sourceLabel],
      chapterCount: Math.max(0, toFiniteInt(segment.chapterCount, 0)),
      segmentIds: [segment.id],
      episodeTitle: title === "" ? null : title,
      customFileName: custom === "" ? null : custom,
    });
  }

  return groups.map((group, episodeIndex) => {
    const episodeNumber = baseEpisode + episodeIndex;
    /* 自定义名原样使用（仅 trim）：非法字符/.mkv 后缀由 validateSplitPlan 明确报错，
       不在纯函数里静默改写用户输入；标题只参与「模板 + 标题」命名，非法字符由
       formatSplitFileNameWithTitle 清理。 */
    const episodeTitle = group.episodeTitle?.trim() ?? "";
    const fileName =
      group.customFileName !== null
        ? group.customFileName.trim()
        : episodeTitle !== ""
          ? formatSplitFileNameWithTitle(
              options.preset,
              options.stem,
              episodeNumber,
              episodeTitle,
              2,
              options.season,
            )
          : formatSplitFileName(options.preset, options.stem, episodeNumber, 2, options.season);
    return {
      episodeIndex,
      episodeNumber,
      episodeTitle: episodeTitle === "" ? null : episodeTitle,
      fileName,
      ranges: group.ranges,
      startNs: group.startNs,
      endNs: group.endNs,
      durationNs: group.durationNs,
      sourceLabels: group.sourceLabels,
      chapterCount: group.chapterCount,
      segmentIds: group.segmentIds,
    };
  });
}

/* ─── 校验 ─────────────────────────────────────────────────────────────── */

const VALID_FILENAME = /^[^<>:"/\\|?*\u0000-\u001f\u007f]+$/u;

function isAbsolutePath(value: string): boolean {
  if (value.startsWith("/")) return true;
  if (/^[A-Za-z]:[\\/]/u.test(value)) return true;
  if (/^\\\\[^\\]+\\[^\\]+/u.test(value)) return true;
  return false;
}

function normalizePathForCompare(value: string): string {
  return value
    .trim()
    .replace(/\//gu, "\\")
    .replace(/\\+$/u, "")
    .toLowerCase();
}

function targetPathOf(outputDir: string, fileName: string): string {
  const dir = outputDir.trim().replace(/[\\/]+$/u, "");
  return `${dir}\\${fileName.trim()}`;
}

/**
 * 提交前校验（只报告，不改写用户输入）。
 *
 * 错误：源为空/非 `.mkv`、输出目录为空/非绝对路径、没有输出、文件名非法/非 `.mkv`/
 * 大小写重复、目标与源文件相同，或导出整文件。显式终点是否到达文件末尾由后端核实。
 */
export function validateSplitPlan(input: ValidateSplitPlanInput): {
  valid: boolean;
  needsCut: boolean;
  errors: string[];
  warnings: string[];
} {
  const errors: string[] = [];
  const warnings: string[] = [];
  const sourceMkv = input.sourceMkv.trim();
  const outputDir = input.outputDir.trim();

  if (sourceMkv === "") {
    errors.push(tr("未选择源 MKV，请选择要分割的 MKV 文件。"));
  } else if (!/\.mkv$/iu.test(sourceMkv)) {
    errors.push(tr("源文件不是 .mkv，仅支持对 Matroska（.mkv）无损分割。"));
  }

  if (outputDir === "") {
    errors.push(tr("未选择输出目录，请选择输出目录。"));
  } else if (!isAbsolutePath(outputDir)) {
    errors.push(tr("输出目录需为完整路径（如 D:\\Rips\\Split）。"));
  }

  if (input.outputs.length === 0) {
    errors.push(tr("没有可导出的片段，请至少保留一个片段并检查切点。"));
  }

  const seenNames = new Set<string>();
  const normalizeSource = normalizePathForCompare(sourceMkv);

  for (const output of input.outputs) {
    const fileName = output.fileName.trim();
    if (fileName === "") {
      errors.push(tr("输出 #{0} 文件名为空。", output.episodeIndex + 1));
      continue;
    }
    if (!VALID_FILENAME.test(fileName)) {
      errors.push(tr("输出文件名含 Windows 禁止字符：{0}", fileName));
    }
    if (!/\.mkv$/iu.test(fileName)) {
      errors.push(tr("输出文件名必须以 .mkv 结尾：{0}", fileName));
    }

    const key = fileName.toLowerCase();
    if (seenNames.has(key)) {
      errors.push(tr("输出文件名重复（不区分大小写）：{0}", fileName));
    } else {
      seenNames.add(key);
    }

    if (sourceMkv !== "") {
      const target = targetPathOf(outputDir, fileName);
      if (normalizePathForCompare(target) === normalizeSource) {
        errors.push(tr("输出文件不能覆盖源文件：{0}", fileName));
      }
    }
  }

  let needsCut = false;
  if (input.outputs.length === 1) {
    const only = input.outputs[0];
    const total =
      typeof input.totalDurationNs === "number" &&
      Number.isFinite(input.totalDurationNs)
        ? input.totalDurationNs
        : null;
    // 和请求体一样以 ranges 为准。跳过中间的花絮再合并前后段，仍然是有效剪辑。
    const ranges = only.ranges.length ? only.ranges : [only];
    const fromStart = ranges[0].startNs === 0 && ranges.every((r, i) => i === 0 || ranges[i - 1].endNs === r.startNs);
    const end = ranges[ranges.length - 1].endNs;
    needsCut = fromStart && end === null;
    if (fromStart && total !== null && end !== null && end >= total) {
      warnings.push(tr("当前范围可能覆盖整个视频，请核对切点。"));
    }
  }

  return { valid: !needsCut && errors.length === 0, errors, warnings, needsCut };
}

/* ─── 请求体 ───────────────────────────────────────────────────────────── */

/**
 * 生成 `chapter_mkv_split` 请求体。
 *
 * 文件名会再次清理（防御 UI 直传）；`ranges` 为空时回退为整段
 * `[startNs, endNs]`，绝不构造无范围输出。
 */
export function buildMkvSplitRequest(
  input: BuildMkvSplitRequestInput,
): MkvSplitRequestDto {
  const segments: SplitSegmentInputDto[] = input.outputs.map((output) => {
    const ranges =
      output.ranges.length > 0
        ? output.ranges.map((range) => copiedRange(range.startNs, range.endNs))
        : [copiedRange(output.startNs, output.endNs)];
    return {
      fileName: sanitizeFileName(output.fileName),
      ranges,
    };
  });

  const total =
    typeof input.totalDurationNs === "number" &&
    Number.isFinite(input.totalDurationNs)
      ? Math.max(0, Math.trunc(input.totalDurationNs))
      : null;

  return {
    sourceMkv: input.sourceMkv.trim(),
    outputDir: input.outputDir.trim(),
    segments,
    totalDurationNs: total,
    overwrite: input.overwrite ?? false,
    trueHdPreroll: input.trueHdPreroll ?? true,
  };
}

/* ─── 错误提示 ─────────────────────────────────────────────────────────── */

/** 后端稳定错误码 → 当前界面语言的操作提示。 */
export const MKV_SPLIT_ERROR_HINTS: Readonly<Record<string, string>> = labels({
  MKVTOOLNIX_DAMAGED: "请在运行环境中修复 MKVToolNix，或选择已有目录。",
  MKVMERGE_NOT_FOUND:
    "未找到 mkvmerge。可直接安装 MKVToolNix，或在运行环境中选择已有目录。",
  MKVEXTRACT_NOT_FOUND:
    "未找到 mkvextract。请安装或修复 MKVToolNix，确保 mkvextract 与 mkvmerge 在同一目录。",
  FLAC_NOT_FOUND:
    "未找到 flac。请在 Windows x64 的运行环境中安装或修复 flac，或将系统安装的 flac 加入 PATH。",
  MKV_SPLIT_AUDIO_FAILED:
    "FLAC 音轨处理失败。请检查源音轨、flac 和可用磁盘空间。",
  MKV_SPLIT_TRUEHD_FAILED:
    "无法安全补入 TrueHD 起音。关闭「保留 TrueHD 起音」可按原轨拆分。",
  MKV_SPLIT_SUBTITLE_FAILED:
    "字幕轨重建失败。请检查源字幕的格式和时间戳。",
  MKV_SPLIT_TIMELINE_FAILED:
    "无法确定实际视频切点。请检查源文件的时间戳和拆分范围。",
  MKV_SPLIT_VERIFY_FAILED:
    "拆分结果未通过校验。请查看错误详情并检查源文件和可用磁盘空间。",
  MKV_SPLIT_EXISTS:
    "目标文件已存在：请勾选「允许覆盖已有文件」，或修改输出文件名或目录后重试。",
  MKV_SPLIT_NOOP:
    "当前拆分没有实际效果。请添加切点或取消勾选不需要的片段。",
  MKV_SPLIT_CANCELLED:
    "分割已取消，未完成的临时文件已清理，已完成的输出文件已保留。",
  MKV_SPLIT_UNSUPPORTED_TRACK:
    "文件中有无法安全拆分的轨道。原文件未改动，可保留整片并用章节导航。",
  MKVMERGE_FAILED:
    "mkvmerge 分割失败，请检查磁盘空间、写入权限和源文件完整性。",
  MKV_SPLIT_RUNNING:
    "已有分割任务在运行，请等待完成或先点击「取消分割」。",
});

/** 从 `[CODE] 说明` 提取稳定码；无码返回 `null`。 */
export function mkvSplitErrorCode(message: string): string | null {
  const match = /^\[([A-Z_]+)\]/u.exec(message.trim());
  return match?.[1] ?? null;
}

/** 未知码/无码返回 `null`，UI 原样展示后端文本。 */
export function describeMkvSplitError(raw: string, isWebUi = false): string | null {
  const code = mkvSplitErrorCode(raw);
  if (code === null) return null;
  if (isWebUi && MKV_SERVER_TOOL_HINTS[code]) return MKV_SERVER_TOOL_HINTS[code];
  return MKV_SPLIT_ERROR_HINTS[code] ?? null;
}
