/**
 * Wave B：`app/src/lib/mkvSplit.ts` 纯函数单测。
 *
 * 运行：`node app/src/lib/mkvSplit.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；本文件与被测模块均无运行时依赖。）
 *
 * 覆盖：
 * - 文件名清理 / 路径 / 命名模板 / 集号补零 / 起始集号；
 * - 模式选择、PlayItem 计划（短片段自动跳过、可恢复、EOF、章节计数）；
 * - 动画 BD 章节节奏建议（15 章/72 分钟 → 5 章×3 集；OVA 双长集；无干净分法返回 null）；
 * - 均匀/均分切点、章节计划（末尾 2s 结束标记不生成 ghost 集）；
 * - mergeWithPrev 相邻 range 合并 / 非相邻保留多段 / 首个合并降级；
 * - 校验：空源、非 mkv、相对输出目录、非法/重复文件名、覆盖源文件、整文件复制与去除中间片段；
 * - 请求体（文件名清理、ranges 复制、overwrite/totalDurationNs）；
 * - 错误码友好提示、时间/时长格式化。
 */

import {
  MKV_SPLIT_NAMING_PRESETS,
  PLAYITEM_EOF_TOLERANCE_NS,
  SHORT_PLAYITEM_THRESHOLD_NS,
  TRAILING_END_MARK_THRESHOLD_NS,
  applyEpisodeTitleBatch,
  buildChapterCutPlan,
  buildManualCutPlan,
  buildMkvSplitRequest,
  buildPlayItemPlan,
  chooseDefaultSplitMode,
  computeEpisodeCountCuts,
  computeUniformChapterCuts,
  countEffectiveChapters,
  describeMkvSplitError,
  effectiveChapterMarks,
  formatManualTime,
  formatOnlineEpisodeTitle,
  formatSplitClock,
  formatSplitDuration,
  formatSplitFileName,
  formatSplitFileNameWithTitle,
  formatSplitTimestamp,
  guideEpisodeRange,
  manualStartsFromPlan,
  matchOnlineEpisodeTitles,
  mkvSplitErrorCode,
  parentDirOfPath,
  parseEpisodeTitleLine,
  parseManualTime,
  resolveSplitOutputs,
  sanitizeFileName,
  sanitizeFileStem,
  stemOfMkvPath,
  suggestAnimeChapterStride,
  suggestGuideChapterCuts,
  validateSplitPlan,
} from "./mkvSplit.ts";
import type {
  AnimeChapterStrideSuggestion,
  OnlineEpisodeEntry,
  OnlineEpisodeTitleLang,
  ResolvedSplitOutput,
  SplitPlanSegment,
} from "./mkvSplit.ts";
import type {
  ChapterMarkDto,
  ChapterPlayItemDto,
  ChapterScanDto,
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

function includes(name: string, actual: string | null, expected: string): void {
  check(
    `${name}（actual=${JSON.stringify(actual)}，expect 含 ${expected}）`,
    actual !== null && actual.includes(expected),
  );
}

/* ─── 夹具 ─────────────────────────────────────────────────────────────── */

const SECOND = 1_000_000_000;
const MINUTE = 60 * SECOND;

function makeScan(overrides: Partial<ChapterScanDto> = {}): ChapterScanDto {
  return {
    source: "D:\\discs\\SHOW_VOL1",
    playlistPath: "D:\\discs\\SHOW_VOL1\\BDMV\\PLAYLIST\\00800.mpls",
    iso: false,
    playlistId: "00800",
    playlistVersion: "0200",
    autoSelected: false,
    playlistsScanned: 1,
    playitemCount: 0,
    multiSegment: false,
    seamlessConnection: false,
    totalDurationNs: 0,
    playitems: [],
    chapters: [],
    marksTotal: 0,
    marksIgnored: 0,
    candidates: [],
    warnings: [],
    timestampSource: "mpls",
    ...overrides,
  };
}

/** 按起点生成章节；时长 = 下一章起点差（末章用 `lastDurationNs`）。 */
function makeChapterStarts(
  startsNs: readonly number[],
  lastDurationNs = 5 * MINUTE,
): ChapterMarkDto[] {
  return startsNs.map((startNs, index) => {
    const next = startsNs[index + 1];
    return {
      index,
      startNs,
      durationNs: next === undefined ? lastDurationNs : next - startNs,
    };
  });
}

function makePlayItem(
  overrides: Partial<ChapterPlayItemDto> & { index: number },
): ChapterPlayItemDto {
  const { index, ...rest } = overrides;
  return {
    index,
    clipId: String(index + 1).padStart(5, "0"),
    startNs: 0,
    inNs: 0,
    outNs: 0,
    durationNs: 0,
    connectionCondition: 0,
    isMultiAngle: false,
    ...rest,
  };
}

/** 15 章 / 72 分钟（每章 4.8 分钟）——经典单 PlayItem 动画盘。 */
function makeAnimeScan({
  chapterCount = 15,
  trailingEndMark = false,
}: {
  chapterCount?: number;
  trailingEndMark?: boolean;
} = {}): ChapterScanDto {
  const totalDurationNs = 72 * MINUTE;
  const spacingNs = totalDurationNs / 15;
  const starts: number[] = [];
  const contentChapters = trailingEndMark ? 15 : chapterCount;
  for (let index = 0; index < contentChapters; index += 1) {
    starts.push(Math.round(index * spacingNs));
  }
  if (trailingEndMark) {
    starts.push(totalDurationNs - SECOND / 2);
  }
  return makeScan({
    totalDurationNs,
    chapters: makeChapterStarts(starts, 2 * MINUTE),
    marksTotal: starts.length,
    playitemCount: 1,
    playitems: [
      makePlayItem({
        index: 0,
        clipId: "00001",
        startNs: 0,
        durationNs: totalDurationNs,
      }),
    ],
  });
}

/* ══════════════════════════════════════════════════════════════════════════
 * 1. 文件名 / 路径 / 命名
 * ══════════════════════════════════════════════════════════════════════════ */

eq(
  "清理：Windows 禁止字符 + 控制字符全部移除",
  sanitizeFileStem('  a<b>c:d"e/f\\g|h?i*j\u0001  '),
  "abcdefghij",
);
eq("清理：中文/空格/连字符保留", sanitizeFileStem("第 01 集 - 序章"), "第 01 集 - 序章");
eq("清理：连续空格折叠", sanitizeFileStem("A    B"), "A B");
eq("清理：末尾点与空格移除", sanitizeFileStem("Episode 01. . "), "Episode 01");
eq("文件名：自动补 .mkv", sanitizeFileName("Episode 01"), "Episode 01.mkv");
eq("文件名：已带 .mkv 不重复", sanitizeFileName("Episode 01.mkv"), "Episode 01.mkv");
eq("文件名：扩展名统一小写", sanitizeFileName("Episode 01.MKV"), "Episode 01.mkv");
eq("文件名：冒号清理后再补后缀", sanitizeFileName("Episode: 01"), "Episode 01.mkv");
eq("文件名：空名兜底", sanitizeFileName("   "), "untitled.mkv");
eq("文件名：末尾非法字符清理", sanitizeFileName("a.mkv?"), "a.mkv");

eq(
  "父目录：Windows 文件",
  parentDirOfPath("D:\\Rips\\Show\\BDMV\\STREAM\\00001.mkv"),
  "D:\\Rips\\Show\\BDMV\\STREAM",
);
eq("父目录：盘根保留分隔符", parentDirOfPath("D:\\a.mkv"), "D:\\");
eq("父目录：仅文件名返回空", parentDirOfPath("a.mkv"), "");
eq("父目录：Unix 路径", parentDirOfPath("/mnt/rips/a.mkv"), "/mnt/rips");
eq("父目录：空路径", parentDirOfPath("  "), "");
eq("主干：去目录与 .mkv", stemOfMkvPath("D:\\Rips\\SHOW_VOL1_t00.mkv"), "SHOW_VOL1_t00");
eq("主干：扩展名大小写不敏感", stemOfMkvPath("D:\\Rips\\SHOW.MKV"), "SHOW");
eq("主干：仅文件名", stemOfMkvPath("SHOW_t00.mkv"), "SHOW_t00");

eq("命名：stem_e", formatSplitFileName("stem_e", "SHOW_VOL1", 1), "SHOW_VOL1 - E01.mkv");
eq(
  "命名：stem_s01e",
  formatSplitFileName("stem_s01e", "SHOW_VOL1", 2),
  "SHOW_VOL1 - S01E02.mkv",
);
eq("命名：e_only", formatSplitFileName("e_only", "SHOW_VOL1", 3), "E03.mkv");
eq("命名：两位补零默认", formatSplitFileName("e_only", "x", 9), "E09.mkv");
eq("命名：宽补零", formatSplitFileName("e_only", "x", 7, 3), "E007.mkv");
eq("命名：极短 padWidth 至少 2", formatSplitFileName("e_only", "x", 7, 1), "E07.mkv");
eq(
  "命名：起始集号 4",
  formatSplitFileName("stem_e", "SHOW_VOL1", 4),
  "SHOW_VOL1 - E04.mkv",
);
eq("命名：空 stem 兜底", formatSplitFileName("e_only", "   ", 1), "E01.mkv");
eq("命名：模板数量", MKV_SPLIT_NAMING_PRESETS.length, 4);

/* ─── 各集标题批量粘贴：行解析 / 带标题命名 ─────────────────────────────── */

eq(
  "标题解析：第1話",
  parseEpisodeTitleLine("第1話 冒険の終わり"),
  "冒険の終わり",
);
eq(
  "标题解析：第02集 全角冒号",
  parseEpisodeTitleLine("第02集：出会い"),
  "出会い",
);
eq("标题解析：第 2 話 空格", parseEpisodeTitleLine("第 2 話： 魔法"), "魔法");
eq("标题解析：01. 前缀", parseEpisodeTitleLine("01. 序章"), "序章");
eq("标题解析：S01E03 - 前缀", parseEpisodeTitleLine("S01E03 - The Journey"), "The Journey");
eq("标题解析：EP01. 前缀", parseEpisodeTitleLine("EP01. Opening"), "Opening");
eq("标题解析：E01 空格前缀", parseEpisodeTitleLine("E01 Opening"), "Opening");
eq("标题解析：1、前缀", parseEpisodeTitleLine("1、出会い"), "出会い");
eq("标题解析：01 - 前缀", parseEpisodeTitleLine("01 - The Journey"), "The Journey");
eq("标题解析：01: 前缀", parseEpisodeTitleLine("01: 序章"), "序章");
eq("标题解析：1984 年份不剥离", parseEpisodeTitleLine("1984"), "1984");
eq(
  "标题解析：2001: A Space Odyssey 不被当作集号（仅清理冒号）",
  parseEpisodeTitleLine("2001: A Space Odyssey"),
  "2001 A Space Odyssey",
);
check(
  "标题解析：2001 开头的标题未被截成 A Space Odyssey",
  parseEpisodeTitleLine("2001: A Space Odyssey").startsWith("2001"),
);
eq("标题解析：707 超出 1..=500 不剥离", parseEpisodeTitleLine("707. Title"), "707. Title");
eq("标题解析：只有集号时保留原行", parseEpisodeTitleLine("第1話"), "第1話");
eq("标题解析：空行", parseEpisodeTitleLine("   "), "");
eq("标题解析：清理 Windows 禁止字符", parseEpisodeTitleLine("01. A: B?"), "A B");

eq(
  "标题命名：stem_e",
  formatSplitFileNameWithTitle("stem_e", "SHOW", 1, "冒険の終わり"),
  "SHOW - E01 - 冒険の終わり.mkv",
);
eq(
  "标题命名：stem_s01e + 清理非法字符",
  formatSplitFileNameWithTitle("stem_s01e", "SHOW", 2, "A: B?"),
  "SHOW - S01E02 - A B.mkv",
);
eq(
  "标题命名：e_only",
  formatSplitFileNameWithTitle("e_only", "ignored", 3, "Finale"),
  "E03 - Finale.mkv",
);
eq(
  "标题命名：空标题回退模板",
  formatSplitFileNameWithTitle("stem_e", "SHOW", 1, "  "),
  "SHOW - E01.mkv",
);
eq(
  "标题命名：宽补零",
  formatSplitFileNameWithTitle("e_only", "x", 7, "Title", 3),
  "E007 - Title.mkv",
);

eq("时间戳：0", formatSplitTimestamp(0), "0:00:00.000");
eq("时间戳：4.5s", formatSplitTimestamp(4_500_000_000), "0:00:04.500");
eq("时间戳：1:02:03.456", formatSplitTimestamp(3_723_456_789_000), "1:02:03.456");
eq("时间戳：负数", formatSplitTimestamp(-1), "—");
eq("时钟：1:02:03", formatSplitClock(3_723_456_789_000), "1:02:03");
eq("时长：24 分钟", formatSplitDuration(24 * MINUTE), "24:00");
eq("时长：75 分钟", formatSplitDuration(75 * MINUTE), "1:15:00");
eq("时长：负数", formatSplitDuration(-5), "—");

/* ══════════════════════════════════════════════════════════════════════════
 * 2. 模式选择 / PlayItem 计划
 * ══════════════════════════════════════════════════════════════════════════ */

eq(
  "默认模式：≥2 个 PlayItem → playitems",
  chooseDefaultSplitMode(
    makeScan({
      playitems: [makePlayItem({ index: 0 }), makePlayItem({ index: 1 })],
    }),
  ),
  "playitems",
);
eq(
  "默认模式：单 PlayItem → chapters",
  chooseDefaultSplitMode(makeScan({ playitems: [makePlayItem({ index: 0 })] })),
  "chapters",
);
eq("默认模式：无 PlayItem → chapters", chooseDefaultSplitMode(makeScan()), "chapters");

const PLAYITEM_TOTAL = 2_960 * SECOND;
const playitemChapters = makeChapterStarts(
  [
    0,
    10 * SECOND,
    20 * SECOND,
    300 * SECOND,
    900 * SECOND,
    1_520 * SECOND,
    2_000 * SECOND,
    PLAYITEM_TOTAL - SECOND / 2,
  ],
  5 * MINUTE,
);
const playitemScan = makeScan({
  totalDurationNs: PLAYITEM_TOTAL,
  playitemCount: 3,
  playitems: [
    makePlayItem({ index: 0, clipId: "00001", startNs: 0, durationNs: 20 * SECOND }),
    makePlayItem({
      index: 1,
      clipId: "00002",
      startNs: 20 * SECOND,
      durationNs: 1_500 * SECOND,
    }),
    makePlayItem({
      index: 2,
      clipId: "00003",
      startNs: 1_520 * SECOND,
      durationNs: 1_440 * SECOND,
    }),
  ],
  chapters: playitemChapters,
});
const playitemPlan = buildPlayItemPlan(playitemScan);

eq("PlayItem：计划段数", playitemPlan.length, 3);
eq(
  "PlayItem：短片段自动不勾选",
  playitemPlan.map((segment) => segment.included),
  [false, true, true],
);
eq(
  "PlayItem：短片段原因原样",
  playitemPlan.map((segment) => segment.autoSkippedReason),
  ["shortPlayItem", null, null],
);
eq(
  "PlayItem：来源标签补 .m2ts",
  playitemPlan.map((segment) => segment.sourceLabel),
  ["00001.m2ts", "00002.m2ts", "00003.m2ts"],
);
eq(
  "PlayItem：起止时间来自 MPLS PlayItem",
  playitemPlan.map((segment) => [segment.startNs, segment.endNs]),
  [
    [0, 20 * SECOND],
    [20 * SECOND, 1_520 * SECOND],
    [1_520 * SECOND, null],
  ],
);
eq(
  "PlayItem：章节计数（半开区间）",
  playitemPlan.map((segment) => segment.chapterCount),
  [2, 3, 3],
);
eq("PlayItem：默认不合并", playitemPlan.map((segment) => segment.mergeWithPrev), [false, false, false]);
eq("PlayItem：稳定 id", playitemPlan.map((segment) => segment.id), ["pi-0", "pi-1", "pi-2"]);
eq(
  "PlayItem：末段在 500ms 容差内 → EOF",
  playitemPlan[2].endNs,
  null,
);
eq("PlayItem：容差常量", PLAYITEM_EOF_TOLERANCE_NS, 500_000_000);
eq("PlayItem：短片段阈值常量", SHORT_PLAYITEM_THRESHOLD_NS, 30 * SECOND);

const allShortScan = makeScan({
  totalDurationNs: 40 * SECOND,
  playitemCount: 2,
  playitems: [
    makePlayItem({ index: 0, startNs: 0, durationNs: 20 * SECOND }),
    makePlayItem({ index: 1, startNs: 20 * SECOND, durationNs: 20 * SECOND }),
  ],
  chapters: makeChapterStarts([0, 20 * SECOND], 5 * SECOND),
});
const allShortPlan = buildPlayItemPlan(allShortScan);
eq(
  "PlayItem：全部短片段时不自动跳过",
  allShortPlan.map((segment) => segment.included),
  [true, true],
);
eq(
  "PlayItem：全部短片段时原因为 null",
  allShortPlan.map((segment) => segment.autoSkippedReason),
  [null, null],
);

const nonEofScan: ChapterScanDto = {
  ...playitemScan,
  totalDurationNs: PLAYITEM_TOTAL + 140 * SECOND,
};
const nonEofPlan = buildPlayItemPlan(nonEofScan);
eq(
  "PlayItem：末段未贴片尾 → 显式 end",
  nonEofPlan[2].endNs,
  2_960 * SECOND,
);

const zeroClipPlan = buildPlayItemPlan(
  makeScan({
    totalDurationNs: 100 * SECOND,
    playitems: [
      makePlayItem({ index: 0, clipId: "  ", startNs: 0, durationNs: 5 * SECOND }),
      makePlayItem({ index: 1, startNs: 5 * SECOND, durationNs: 95 * SECOND }),
    ],
  }),
);
eq("PlayItem：空 clipId 兜底标签", zeroClipPlan[0].sourceLabel, "片段 1");

/* ══════════════════════════════════════════════════════════════════════════
 * 3. 动画 BD 章节节奏建议 / 切点
 * ══════════════════════════════════════════════════════════════════════════ */

const animeSuggestion = suggestAnimeChapterStride(makeAnimeScan());
eq("建议：15 章 / 72 分钟 → 时间", {
  chaptersPerEpisode: animeSuggestion?.chaptersPerEpisode,
  episodeCount: animeSuggestion?.episodeCount,
  avgDurationNs: animeSuggestion?.avgDurationNs,
}, {
  chaptersPerEpisode: 5,
  episodeCount: 3,
  avgDurationNs: 24 * MINUTE,
});
includes("建议：文案含每 5 章", animeSuggestion?.label ?? null, "每 5 章一集");
includes("建议：文案含 3 集", animeSuggestion?.label ?? null, "3 集");
includes("建议：文案含 24:00", animeSuggestion?.label ?? null, "24:00/集");
check("建议：label 以「推荐：」开头", animeSuggestion?.label.startsWith("推荐：") === true);

const trailingSuggestion = suggestAnimeChapterStride(
  makeAnimeScan({ trailingEndMark: true }),
);
eq(
  "建议：末尾 0.5s 结束标记被忽略",
  trailingSuggestion?.chaptersPerEpisode,
  5,
);
eq("建议：末尾标记不影响集数", trailingSuggestion?.episodeCount, 3);

const longSeries = makeScan({
  totalDurationNs: 144 * MINUTE,
  chapters: makeChapterStarts(
    Array.from({ length: 36 }, (_, index) => index * 4 * MINUTE),
    4 * MINUTE,
  ),
});
const longSuggestion = suggestAnimeChapterStride(longSeries);
eq("建议：36 章 / 144 分钟 → 6 章×6 集", {
  per: longSuggestion?.chaptersPerEpisode,
  episodes: longSuggestion?.episodeCount,
}, { per: 6, episodes: 6 });

const ovaScan = makeScan({
  totalDurationNs: 100 * MINUTE,
  chapters: makeChapterStarts(
    Array.from({ length: 8 }, (_, index) => index * (100 / 8) * MINUTE),
    12 * MINUTE,
  ),
});
const ovaSuggestion = suggestAnimeChapterStride(ovaScan);
eq("建议：OVA 双长集 → 4 章×2 集", {
  per: ovaSuggestion?.chaptersPerEpisode,
  episodes: ovaSuggestion?.episodeCount,
}, { per: 4, episodes: 2 });
includes("建议：OVA 文案 50:00", ovaSuggestion?.label ?? null, "50:00/集");

const primeScan = makeScan({
  totalDurationNs: 72 * MINUTE,
  chapters: makeChapterStarts(
    Array.from({ length: 7 }, (_, index) => index * (72 / 7) * MINUTE),
    10 * MINUTE,
  ),
});
eq("建议：无干净分法返回 null", suggestAnimeChapterStride(primeScan), null);
eq(
  "建议：总时长未知返回 null",
  suggestAnimeChapterStride(
    makeScan({
      totalDurationNs: 0,
      chapters: makeChapterStarts([0, MINUTE, 2 * MINUTE], MINUTE),
    }),
  ),
  null,
);
eq(
  "建议：单章节返回 null",
  suggestAnimeChapterStride(
    makeScan({
      totalDurationNs: 24 * MINUTE,
      chapters: makeChapterStarts([0], 24 * MINUTE),
    }),
  ),
  null,
);

const emptySuggestion: AnimeChapterStrideSuggestion | null = null;
eq("建议：空夹具类型可空", emptySuggestion, null);

eq("切点：15 章每 5 章一集", computeUniformChapterCuts(15, 5), [5, 10]);
eq("切点：14 章每 4 章一集", computeUniformChapterCuts(14, 4), [4, 8, 12]);
eq("切点：每 N 章超出总数", computeUniformChapterCuts(4, 5), []);
eq("切点：非法章数", computeUniformChapterCuts(-1, 5), []);
eq("切点：非法每集章数", computeUniformChapterCuts(15, 0), []);
eq("均分：15 章 3 集", computeEpisodeCountCuts(15, 3), [5, 10]);
eq("均分：10 章 3 集", computeEpisodeCountCuts(10, 3), [3, 7]);
eq("均分：3 章 3 集", computeEpisodeCountCuts(3, 3), [1, 2]);
eq("均分：2 章 3 集（去重）", computeEpisodeCountCuts(2, 3), [1]);
eq("均分：1 章 3 集", computeEpisodeCountCuts(1, 3), []);
eq("均分：3 集非法章数", computeEpisodeCountCuts(-5, 3), []);
eq("均分：非法集数退化为 1", computeEpisodeCountCuts(10, 0), []);

/* ══════════════════════════════════════════════════════════════════════════
 * 4. 章节计划（含末尾结束标记）
 * ══════════════════════════════════════════════════════════════════════════ */

const animeScan = makeAnimeScan();
const animeCuts = computeUniformChapterCuts(countEffectiveChapters(animeScan), 5);
const chapterPlan = buildChapterCutPlan(animeScan, animeCuts);

eq("章节计划：3 段", chapterPlan.length, 3);
eq(
  "章节计划：来源标签（en dash）",
  chapterPlan.map((segment) => segment.sourceLabel),
  ["第 1–5 章", "第 6–10 章", "第 11–15 章"],
);
eq("章节计划：章节计数", chapterPlan.map((segment) => segment.chapterCount), [5, 5, 5]);
eq(
  "章节计划：起点",
  chapterPlan.map((segment) => segment.startNs),
  [0, 5 * 4.8 * MINUTE, 10 * 4.8 * MINUTE],
);
eq(
  "章节计划：末段到 EOF",
  chapterPlan[2].endNs,
  null,
);
eq(
  "章节计划：末段时长扣到总时长",
  chapterPlan[2].durationNs,
  24 * MINUTE,
);
eq("章节计划：全部默认勾选", chapterPlan.every((segment) => segment.included), true);
eq("章节计划：默认不合并", chapterPlan.every((segment) => !segment.mergeWithPrev), true);
eq("章节计划：id 稳定", chapterPlan.map((segment) => segment.id), ["ch-0", "ch-5", "ch-10"]);

const messyCutsPlan = buildChapterCutPlan(animeScan, [10, 5, 5, 0, 15, -3, Number.NaN]);
eq(
  "章节计划：切点排序/去重/越界剔除",
  messyCutsPlan.map((segment) => segment.sourceLabel),
  ["第 1–5 章", "第 6–10 章", "第 11–15 章"],
);

const uncutPlan = buildChapterCutPlan(animeScan, []);
eq("章节计划：无切点 → 单段", uncutPlan.length, 1);
eq("章节计划：无切点标签", uncutPlan[0].sourceLabel, "第 1–15 章");
eq("章节计划：无切点章节数", uncutPlan[0].chapterCount, 15);
eq("章节计划：无切点末段 EOF", uncutPlan[0].endNs, null);

const trailingScan = makeAnimeScan({ trailingEndMark: true });
eq("末尾标记：有效章节数 15", countEffectiveChapters(trailingScan), 15);
eq("末尾标记：原始章节数 16", trailingScan.chapters.length, 16);
eq("末尾标记：有效 marks 长度", effectiveChapterMarks(trailingScan).length, 15);
const onePerChapter = buildChapterCutPlan(trailingScan, computeUniformChapterCuts(15, 1));
eq("每章一个文件不拆出片尾标记", onePerChapter.length, 15);
eq("逐章最后一个到文件末尾", onePerChapter[14].endNs, null);
eq("逐章编号不带集号前缀", formatSplitFileNameWithTitle("number", "Disc", 2, "夜の海"), "02 - 夜の海.mkv");
eq("逐章无名称时仅用编号", formatSplitFileName("number", "Disc", 8), "08.mkv");
const trailingPlan = buildChapterCutPlan(trailingScan, [5, 10]);
eq("末尾标记：仍为 3 段（无 ghost 末集）", trailingPlan.length, 3);
eq(
  "末尾标记：末段不为 0 秒",
  trailingPlan[2].durationNs,
  24 * MINUTE,
);
eq(
  "末尾标记：末段起点为第 11 章",
  trailingPlan[2].startNs,
  10 * 4.8 * MINUTE,
);
check(
  "末尾标记：不会出现 15 号切点段",
  trailingPlan.every((segment) => !segment.id.endsWith("-15")),
);
eq("末尾标记：阈值 2 秒", TRAILING_END_MARK_THRESHOLD_NS, 2 * SECOND);

const singleChapterScan = makeScan({
  totalDurationNs: 10 * MINUTE,
  chapters: makeChapterStarts([0], 10 * MINUTE),
});
const singlePlan = buildChapterCutPlan(singleChapterScan, []);
eq("章节计划：单章标签", singlePlan[0].sourceLabel, "第 1 章");
eq("章节计划：空章节返回空", buildChapterCutPlan(makeScan(), []), []);

/* ══════════════════════════════════════════════════════════════════════════
 * 5. 输出解析 / 合并 / 起始集号
 * ══════════════════════════════════════════════════════════════════════════ */

const resolved = resolveSplitOutputs(chapterPlan, {
  preset: "stem_e",
  stem: "SHOW_VOL1",
  startEpisode: 1,
});
eq("解析：输出数量", resolved.length, 3);
eq(
  "解析：默认文件名",
  resolved.map((output) => output.fileName),
  ["SHOW_VOL1 - E01.mkv", "SHOW_VOL1 - E02.mkv", "SHOW_VOL1 - E03.mkv"],
);
eq("解析：集号", resolved.map((output) => output.episodeNumber), [1, 2, 3]);
eq("解析：每段单 range", resolved.map((output) => output.ranges.length), [1, 1, 1]);
eq(
  "解析：范围来自 MPLS",
  resolved[0].ranges,
  [{ startNs: 0, endNs: 5 * 4.8 * MINUTE }],
);
eq("解析：来源标签透传", resolved[0].sourceLabels, ["第 1–5 章"]);
eq("解析：章节总数", resolved.reduce((sum, output) => sum + output.chapterCount, 0), 15);

const startAtFour = resolveSplitOutputs(chapterPlan, {
  preset: "stem_e",
  stem: "SHOW_VOL2",
  startEpisode: 4,
});
eq(
  "解析：起始集号 4 → E04/E05/E06",
  startAtFour.map((output) => output.fileName),
  ["SHOW_VOL2 - E04.mkv", "SHOW_VOL2 - E05.mkv", "SHOW_VOL2 - E06.mkv"],
);
eq(
  "解析：episodeNumber = startEpisode + index",
  startAtFour.map((output) => output.episodeNumber),
  [4, 5, 6],
);

eq(
  "解析：S01E 命名",
  resolveSplitOutputs(chapterPlan, {
    preset: "stem_s01e",
    stem: "SHOW",
    startEpisode: 1,
  }).map((output) => output.fileName),
  ["SHOW - S01E01.mkv", "SHOW - S01E02.mkv", "SHOW - S01E03.mkv"],
);
eq(
  "解析：仅 E 命名 + 起始 4",
  resolveSplitOutputs(chapterPlan, {
    preset: "e_only",
    stem: "ignored",
    startEpisode: 4,
  }).map((output) => output.fileName),
  ["E04.mkv", "E05.mkv", "E06.mkv"],
);

const mergeContiguousSegments: SplitPlanSegment[] = chapterPlan.map((segment, index) =>
  index === 1 ? { ...segment, mergeWithPrev: true } : segment,
);
const mergedContiguous = resolveSplitOutputs(mergeContiguousSegments, {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 1,
});
eq("合并：相邻合段后输出数", mergedContiguous.length, 2);
eq("合并：第一集含两段", mergedContiguous[0].segmentIds.length, 2);
eq("合并：相邻 range 合并为一段", mergedContiguous[0].ranges.length, 1);
eq(
  "合并：range 覆盖两段",
  mergedContiguous[0].ranges[0],
  { startNs: 0, endNs: 10 * 4.8 * MINUTE },
);
eq("合并：集号连续", mergedContiguous.map((output) => output.episodeNumber), [1, 2]);
eq(
  "合并：章节数累加",
  mergedContiguous[0].chapterCount,
  10,
);
eq(
  "合并：来源标签累加",
  mergedContiguous[0].sourceLabels,
  ["第 1–5 章", "第 6–10 章"],
);
eq(
  "合并：时长累加",
  mergedContiguous[0].durationNs,
  10 * 4.8 * MINUTE,
);

/* ─── 各集标题批量粘贴：映射到输出首领段 ───────────────────────────────── */

eq(
  "批量标题：合并输出首领为首段",
  mergedContiguous[0].segmentIds,
  ["ch-0", "ch-5"],
);
const mergedTitleBatch = applyEpisodeTitleBatch(
  mergeContiguousSegments,
  mergedContiguous,
  "第1話 冒険の終わり\n\n第2話 別に魔法じゃなくたって…",
  { preset: "stem_e", stem: "SHOW", startEpisode: 1 },
);
eq("批量标题：应用 2 集", mergedTitleBatch.appliedCount, 2);
eq("批量标题：跳过 1 个空行", mergedTitleBatch.skippedEmptyLines, 1);
eq(
  "批量标题：只写首领段（合并段不重复命名）",
  Object.keys(mergedTitleBatch.patches),
  ["ch-0", "ch-10"],
);
eq("批量标题：第一集标题", mergedTitleBatch.patches["ch-0"], {
  episodeTitle: "冒険の終わり",
  customFileName: null,
});
eq("批量标题：第二集标题", mergedTitleBatch.patches["ch-10"], {
  episodeTitle: "別に魔法じゃなくたって…",
  customFileName: null,
});
eq("批量标题：未命名输出无补丁", mergedTitleBatch.patches["ch-5"], undefined);

const startFourOutputs = resolveSplitOutputs(chapterPlan, {
  preset: "e_only",
  stem: "SHOW",
  startEpisode: 4,
});
const startFourBatch = applyEpisodeTitleBatch(
  chapterPlan,
  startFourOutputs,
  "01. Opening\n02. Journey\n03. Finale",
  { preset: "e_only", stem: "SHOW", startEpisode: 4 },
);
eq("批量标题：e_only 起始集号 4", startFourBatch.patches, {
  "ch-0": { episodeTitle: "Opening", customFileName: null },
  "ch-5": { episodeTitle: "Journey", customFileName: null },
  "ch-10": { episodeTitle: "Finale", customFileName: null },
});
eq("批量标题：无空行", startFourBatch.skippedEmptyLines, 0);
eq("批量标题：应用全部 3 集", startFourBatch.appliedCount, 3);

const extraTitlesBatch = applyEpisodeTitleBatch(
  chapterPlan,
  resolved,
  "第1話 A\n第2話 B\n第3話 C\n第4話 D",
  { preset: "stem_e", stem: "SHOW", startEpisode: 1 },
);
eq("批量标题：多余标题被忽略", extraTitlesBatch.appliedCount, 3);
eq("批量标题：多余标题不产生补丁", Object.keys(extraTitlesBatch.patches).length, 3);

const shortTitlesBatch = applyEpisodeTitleBatch(
  chapterPlan,
  resolved,
  "第1話 Only",
  { preset: "stem_e", stem: "SHOW", startEpisode: 1 },
);
eq("批量标题：标题不足只命名前面", shortTitlesBatch.appliedCount, 1);
eq("批量标题：后续输出保持模板", shortTitlesBatch.patches["ch-5"], undefined);

const emptyBatch = applyEpisodeTitleBatch(chapterPlan, resolved, "\n  \n", {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 1,
});
eq("批量标题：全空文本无补丁", emptyBatch.patches, {});
eq("批量标题：全空文本应用 0 集", emptyBatch.appliedCount, 0);
eq("批量标题：全空文本跳过 3 行", emptyBatch.skippedEmptyLines, 3);

/* ─── 分集标题：模板 / 起始集号变化后仍保留并自动重算文件名 ─────────────── */

const episodeTitles = ["冒険の終わり", "別に魔法じゃなくたって…", "人を殺す魔法"];
const titledSegments: SplitPlanSegment[] = chapterPlan.map((segment, index) => ({
  ...segment,
  episodeTitle: episodeTitles[index] ?? null,
}));

const titledStemE = resolveSplitOutputs(titledSegments, {
  preset: "stem_e",
  stem: "Frieren",
  startEpisode: 1,
});
eq(
  "分集标题：episodeTitle 透传到输出",
  titledStemE.map((output) => output.episodeTitle),
  episodeTitles,
);
eq(
  "分集标题：stem_e 带标题文件名",
  titledStemE.map((output) => output.fileName),
  [
    "Frieren - E01 - 冒険の終わり.mkv",
    "Frieren - E02 - 別に魔法じゃなくたって….mkv",
    "Frieren - E03 - 人を殺す魔法.mkv",
  ],
);

const titledS01E = resolveSplitOutputs(titledSegments, {
  preset: "stem_s01e",
  stem: "Frieren",
  startEpisode: 1,
});
eq(
  "分集标题：切换 S01E01 后标题不丢失",
  titledS01E.map((output) => output.episodeTitle),
  episodeTitles,
);
eq(
  "分集标题：切换 S01E01 后文件名自动重算",
  titledS01E.map((output) => output.fileName),
  [
    "Frieren - S01E01 - 冒険の終わり.mkv",
    "Frieren - S01E02 - 別に魔法じゃなくたって….mkv",
    "Frieren - S01E03 - 人を殺す魔法.mkv",
  ],
);

const titledStartFour = resolveSplitOutputs(titledSegments, {
  preset: "stem_e",
  stem: "Frieren",
  startEpisode: 4,
});
eq(
  "分集标题：起始集号 1→4 后文件名自动重算",
  titledStartFour.map((output) => output.fileName),
  [
    "Frieren - E04 - 冒険の終わり.mkv",
    "Frieren - E05 - 別に魔法じゃなくたって….mkv",
    "Frieren - E06 - 人を殺す魔法.mkv",
  ],
);
eq(
  "分集标题：起始集号变化不丢标题",
  titledStartFour.map((output) => output.episodeTitle),
  episodeTitles,
);
eq(
  "分集标题：起始集号变化不改集号映射",
  titledStartFour.map((output) => output.episodeNumber),
  [4, 5, 6],
);

const customOverTitle = resolveSplitOutputs(
  [
    { ...titledSegments[0], customFileName: "My Cut.mkv" },
    titledSegments[1],
    titledSegments[2],
  ],
  { preset: "stem_s01e", stem: "Frieren", startEpisode: 4 },
);
eq("分集标题：customFileName 优先于 episodeTitle", customOverTitle[0].fileName, "My Cut.mkv");
eq(
  "分集标题：整名覆盖时 episodeTitle 仍保留",
  customOverTitle[0].episodeTitle,
  "冒険の終わり",
);
eq(
  "分集标题：整名覆盖只影响该集",
  customOverTitle.slice(1).map((output) => output.fileName),
  [
    "Frieren - S01E05 - 別に魔法じゃなくたって….mkv",
    "Frieren - S01E06 - 人を殺す魔法.mkv",
  ],
);

const templateChangeBatch = applyEpisodeTitleBatch(
  chapterPlan,
  resolved,
  "第1話 冒険の終わり\n第2話 別に魔法じゃなくたって…\n第3話 人を殺す魔法",
  { preset: "stem_e", stem: "Frieren", startEpisode: 1 },
);
const templateChangedSegments: SplitPlanSegment[] = chapterPlan.map((segment) => {
  const patch = templateChangeBatch.patches[segment.id];
  return patch === undefined ? segment : { ...segment, ...patch };
});
eq(
  "分集标题：批量粘贴后 customFileName 全部清空",
  Object.values(templateChangeBatch.patches).every(
    (patch) => patch.customFileName === null,
  ),
  true,
);
eq(
  "分集标题：批量粘贴后切换模板仍保留标题",
  resolveSplitOutputs(templateChangedSegments, {
    preset: "stem_s01e",
    stem: "Frieren",
    startEpisode: 1,
  }).map((output) => output.fileName),
  [
    "Frieren - S01E01 - 冒険の終わり.mkv",
    "Frieren - S01E02 - 別に魔法じゃなくたって….mkv",
    "Frieren - S01E03 - 人を殺す魔法.mkv",
  ],
);
eq(
  "分集标题：批量粘贴后切换起始集号仍自动重算",
  resolveSplitOutputs(templateChangedSegments, {
    preset: "stem_e",
    stem: "Frieren",
    startEpisode: 4,
  }).map((output) => output.fileName),
  [
    "Frieren - E04 - 冒険の終わり.mkv",
    "Frieren - E05 - 別に魔法じゃなくたって….mkv",
    "Frieren - E06 - 人を殺す魔法.mkv",
  ],
);

/* ─── 在线标题：语言格式化 / 按集号 vs 按顺序 ───────────────────────────── */

const bilingualEntry: OnlineEpisodeEntry = {
  episodeNumber: 1,
  title: "The Journey",
  titleCn: "旅程",
};
eq(
  "在线标题：cn_first 中文优先",
  formatOnlineEpisodeTitle(bilingualEntry, "cn_first"),
  "旅程",
);
eq(
  "在线标题：cn_first 无中文回退原名",
  formatOnlineEpisodeTitle(
    { episodeNumber: 2, title: "The Journey", titleCn: "  " },
    "cn_first",
  ),
  "The Journey",
);
eq(
  "在线标题：orig 原名优先",
  formatOnlineEpisodeTitle(bilingualEntry, "orig"),
  "The Journey",
);
eq(
  "在线标题：orig 无原名回退中文",
  formatOnlineEpisodeTitle(
    { episodeNumber: 3, title: "", titleCn: "旅程" },
    "orig",
  ),
  "旅程",
);
eq(
  "在线标题：bilingual 双语",
  formatOnlineEpisodeTitle(bilingualEntry, "bilingual"),
  "旅程 (The Journey)",
);
eq(
  "在线标题：bilingual 中/原名相同不重复",
  formatOnlineEpisodeTitle(
    { episodeNumber: 4, title: "旅程", titleCn: "旅程" },
    "bilingual",
  ),
  "旅程",
);
eq(
  "在线标题：bilingual 仅中文",
  formatOnlineEpisodeTitle(
    { episodeNumber: 5, title: "", titleCn: "旅程" },
    "bilingual",
  ),
  "旅程",
);
eq(
  "在线标题：bilingual 仅原名",
  formatOnlineEpisodeTitle(
    { episodeNumber: 6, title: "The Journey", titleCn: null },
    "bilingual",
  ),
  "The Journey",
);
eq(
  "在线标题：清理 Windows 禁止字符",
  formatOnlineEpisodeTitle(
    { episodeNumber: 7, title: "A: B? C*", titleCn: null },
    "orig",
  ),
  "A B C",
);
eq(
  "在线标题：全空返回空串",
  formatOnlineEpisodeTitle({ episodeNumber: 8, title: "  ", titleCn: "" }, "cn_first"),
  "",
);

const langCases: ReadonlyArray<[string, OnlineEpisodeTitleLang, string]> = [
  ["cn_first", "cn_first", "第4集 中文"],
  ["orig", "orig", "第4話 オリジナル"],
  ["bilingual", "bilingual", "第4集 中文 (第4話 オリジナル)"],
];
for (const [label, lang, expected] of langCases) {
  eq(
    `在线匹配：Vol.2 ${label} 第 4 集标题`,
    matchOnlineEpisodeTitles(
      resolveSplitOutputs(chapterPlan, {
        preset: "stem_s01e",
        stem: "Frieren",
        startEpisode: 4,
      }),
      [
        {
          episodeNumber: 4,
          title: "第4話 オリジナル",
          titleCn: "第4集 中文",
        },
      ],
      { matchMode: "by_number", lang },
    ).preview[0].matchedTitle,
    expected,
  );
}

const vol2Outputs = resolveSplitOutputs(chapterPlan, {
  preset: "stem_s01e",
  stem: "Frieren",
  startEpisode: 4,
});
const vol2Episodes: OnlineEpisodeEntry[] = Array.from({ length: 28 }, (_, index) => ({
  episodeNumber: index + 1,
  title: `第${index + 1}話 オリジナル`,
  titleCn: `第${index + 1}集 中文`,
}));
const vol2ByNumber = matchOnlineEpisodeTitles(vol2Outputs, vol2Episodes, {
  matchMode: "by_number",
  lang: "cn_first",
});
eq("在线匹配：Vol.2 按集号匹配 3 集", vol2ByNumber.matchedCount, 3);
eq(
  "在线匹配：Vol.2 预览集号为 E04/E05/E06",
  vol2ByNumber.preview.map((item) => item.episodeNumber),
  [4, 5, 6],
);
eq(
  "在线匹配：Vol.2 拿到第 4–6 集标题（不是前 3 集）",
  vol2ByNumber.preview.map((item) => item.matchedTitle),
  ["第4集 中文", "第5集 中文", "第6集 中文"],
);
eq(
  "在线匹配：补丁只写首领段",
  Object.keys(vol2ByNumber.patches),
  ["ch-0", "ch-5", "ch-10"],
);
eq(
  "在线匹配：补丁清空 customFileName",
  Object.values(vol2ByNumber.patches).every((patch) => patch.customFileName === null),
  true,
);

const vol2Sequential = matchOnlineEpisodeTitles(vol2Outputs, vol2Episodes.slice(3, 6), {
  matchMode: "sequential",
  lang: "cn_first",
});
eq("在线匹配：按顺序填入 3 集", vol2Sequential.matchedCount, 3);
eq(
  "在线匹配：按顺序 E04 输出拿第 1 个条目（第 4 集）",
  vol2Sequential.preview.map((item) => item.matchedTitle),
  ["第4集 中文", "第5集 中文", "第6集 中文"],
);

const shortSequential = matchOnlineEpisodeTitles(vol2Outputs, vol2Episodes.slice(0, 2), {
  matchMode: "sequential",
  lang: "orig",
});
eq("在线匹配：按顺序来源不足只匹配 2 集", shortSequential.matchedCount, 2);
eq(
  "在线匹配：按顺序未匹配项预览为 null",
  shortSequential.preview[2].matchedTitle,
  null,
);
eq(
  "在线匹配：按顺序来源不足仍返回完整预览",
  shortSequential.preview.length,
  3,
);

const noNumberMatch = matchOnlineEpisodeTitles(
  vol2Outputs,
  [{ episodeNumber: 1, title: "Only" }],
  { matchMode: "by_number", lang: "orig" },
);
eq("在线匹配：按集号无对应集时 0 匹配", noNumberMatch.matchedCount, 0);
eq("在线匹配：无匹配仍返回完整预览", noNumberMatch.preview.length, 3);
eq("在线匹配：无匹配 preview 为 null", noNumberMatch.preview[0].matchedTitle, null);

const blankOnlineMatch = matchOnlineEpisodeTitles(
  vol2Outputs,
  [{ episodeNumber: 4, title: "   ", titleCn: null }],
  { matchMode: "by_number", lang: "cn_first" },
);
eq("在线匹配：空标题不算匹配", blankOnlineMatch.matchedCount, 0);

const mergedOnlineMatch = matchOnlineEpisodeTitles(mergedContiguous, vol2Episodes, {
  matchMode: "by_number",
  lang: "orig",
});
eq(
  "在线匹配：合并输出只写首领段",
  Object.keys(mergedOnlineMatch.patches),
  ["ch-0", "ch-10"],
);

const nonContiguousSegments: SplitPlanSegment[] = [
  {
    id: "a",
    included: true,
    mergeWithPrev: false,
    startNs: 0,
    endNs: 100 * SECOND,
    durationNs: 100 * SECOND,
    sourceLabel: "00001.m2ts",
    chapterCount: 2,
    autoSkippedReason: null,
    episodeTitle: null,
    customFileName: null,
  },
  {
    id: "b",
    included: true,
    mergeWithPrev: true,
    startNs: 200 * SECOND,
    endNs: 300 * SECOND,
    durationNs: 100 * SECOND,
    sourceLabel: "00002.m2ts",
    chapterCount: 3,
    autoSkippedReason: null,
    episodeTitle: null,
    customFileName: null,
  },
];
const mergedNonContiguous = resolveSplitOutputs(nonContiguousSegments, {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 1,
});
eq("合并：非相邻输出仍为 1 集", mergedNonContiguous.length, 1);
eq("合并：非相邻保留 2 个 range", mergedNonContiguous[0].ranges.length, 2);
eq(
  "合并：非相邻 ranges 原样",
  mergedNonContiguous[0].ranges,
  [
    { startNs: 0, endNs: 100 * SECOND },
    { startNs: 200 * SECOND, endNs: 300 * SECOND },
  ],
);
eq("合并：非相邻总时长只算实际内容", mergedNonContiguous[0].durationNs, 200 * SECOND);
eq("合并：非相邻章节数累加", mergedNonContiguous[0].chapterCount, 5);

const firstMergeSegments: SplitPlanSegment[] = [
  { ...nonContiguousSegments[0], included: true, mergeWithPrev: true },
  { ...nonContiguousSegments[1], included: true, mergeWithPrev: false },
];
const firstMerge = resolveSplitOutputs(firstMergeSegments, {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 1,
});
eq("合并：首段 mergeWithPrev 无法合并 → 独立输出", firstMerge.length, 2);
eq("合并：首段仍从 0 开始", firstMerge[0].startNs, 0);

const excludedSegments: SplitPlanSegment[] = chapterPlan.map((segment, index) =>
  index === 1 ? { ...segment, included: false } : segment,
);
const excludedResolved = resolveSplitOutputs(excludedSegments, {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 1,
});
eq("过滤：跳过未勾选段", excludedResolved.length, 2);
eq(
  "过滤：集号按生效输出重排",
  excludedResolved.map((output) => output.episodeNumber),
  [1, 2],
);

const customSegments: SplitPlanSegment[] = chapterPlan.map((segment, index) => {
  if (index === 0) return { ...segment, customFileName: "  My Episode.mkv  " };
  if (index === 1) return { ...segment, customFileName: "  " };
  return segment;
});
const customResolved = resolveSplitOutputs(customSegments, {
  preset: "stem_e",
  stem: "SHOW",
  startEpisode: 4,
});
eq("自定义文件名：原样使用（仅 trim）", customResolved[0].fileName, "My Episode.mkv");
eq("自定义文件名：空白回退模板", customResolved[1].fileName, "SHOW - E05.mkv");
eq("自定义文件名：后续仍按集号", customResolved[2].fileName, "SHOW - E06.mkv");
eq("自定义文件名：集号仍连续", customResolved.map((output) => output.episodeNumber), [4, 5, 6]);

const invalidCustomName = resolveSplitOutputs(
  [{ ...chapterPlan[0], customFileName: "Bad:Name" }],
  { preset: "stem_e", stem: "SHOW", startEpisode: 1 },
);
eq("自定义文件名：不静默清理非法字符（由校验报错）", invalidCustomName[0].fileName, "Bad:Name");
const invalidCustomValidation = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: invalidCustomName,
});
includes("自定义文件名：非法字符由校验拦截", invalidCustomValidation.errors.join(" "), "禁止字符");
eq(
  "过滤：全部未勾选返回空",
  resolveSplitOutputs(
    chapterPlan.map((segment) => ({ ...segment, included: false })),
    { preset: "stem_e", stem: "SHOW", startEpisode: 1 },
  ),
  [],
);

/* ══════════════════════════════════════════════════════════════════════════
 * 6. 校验 / 请求体 / 错误提示
 * ══════════════════════════════════════════════════════════════════════════ */

const validOutputs: ResolvedSplitOutput[] = resolved;
const validPlan = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW_VOL1.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: validOutputs,
  totalDurationNs: 72 * MINUTE,
});
eq("校验：合法计划 valid", validPlan.valid, true);
eq("校验：合法计划无错误", validPlan.errors, []);
eq("校验：合法计划无警告", validPlan.warnings, []);

const emptySource = validateSplitPlan({
  sourceMkv: "  ",
  outputDir: "D:\\Rips\\Split",
  outputs: validOutputs,
});
eq("校验：空源 invalid", emptySource.valid, false);
includes("校验：空源提示", emptySource.errors.join(" "), "未选择源 MKV");

const nonMkvSource = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mp4",
  outputDir: "D:\\Rips\\Split",
  outputs: validOutputs,
});
includes("校验：非 mkv 源码", nonMkvSource.errors.join(" "), ".mkv");

const relativeDir = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "Split",
  outputs: validOutputs,
});
includes("校验：相对输出目录拒绝", relativeDir.errors.join(" "), "完整路径");

const noOutputs = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [],
});
eq("校验：无输出 invalid", noOutputs.valid, false);
includes("校验：无输出提示", noOutputs.errors.join(" "), "没有可导出的片段");

const invalidName = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [
    {
      ...validOutputs[0],
      fileName: "E01?.mkv",
    },
  ],
});
includes("校验：非法字符拒绝", invalidName.errors.join(" "), "禁止字符");

const missingSuffix = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [{ ...validOutputs[0], fileName: "E01" }],
});
includes("校验：非 .mkv 拒绝", missingSuffix.errors.join(" "), "必须以 .mkv 结尾");

const duplicateNames = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [
    { ...validOutputs[0], fileName: "E01.mkv" },
    { ...validOutputs[1], fileName: "e01.MKV" },
  ],
});
includes("校验：大小写重复拒绝", duplicateNames.errors.join(" "), "文件名重复");

const overwriteSource = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips",
  outputs: [{ ...validOutputs[0], fileName: "SHOW.mkv" }],
});
includes("校验：目标等于源文件拒绝", overwriteSource.errors.join(" "), "不能覆盖源文件");

const overwriteSourceSlash = validateSplitPlan({
  sourceMkv: "D:/Rips/SHOW.mkv",
  outputDir: "D:\\Rips\\",
  outputs: [{ ...validOutputs[0], fileName: "show.MKV" }],
});
includes(
  "校验：斜杠/盘符大小写不敏感仍识别覆盖源",
  overwriteSourceSlash.errors.join(" "),
  "不能覆盖源文件",
);

const checkSingleOutput = (ranges: ResolvedSplitOutput["ranges"]) => validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [{ ...validOutputs[0], startNs: 0, endNs: null, durationNs: 72 * MINUTE, ranges }],
  totalDurationNs: 72 * MINUTE,
});
const noopPlan = checkSingleOutput([{ startNs: 0, endNs: null }]);
eq("校验：后端拒绝的整文件复制应阻止提交", noopPlan.valid, false);
eq("校验：等待用户设置切点", noopPlan.needsCut, true);
eq("校验：范围为空时按输出起止点确认", checkSingleOutput([]).valid, false);
eq("校验：首尾连续的合并仍覆盖整文件", checkSingleOutput([
  { startNs: 0, endNs: MINUTE }, { startNs: MINUTE, endNs: null },
]).valid, false);
const edited = checkSingleOutput([{ startNs: 0, endNs: MINUTE }, { startNs: 2 * MINUTE, endNs: null }]);
eq("校验：删掉中间片段可导出", edited.valid, true);
eq("校验：删掉中间片段不应提示覆盖全片", edited.warnings, []);
const explicitEnd = checkSingleOutput([{ startNs: 0, endNs: 72 * MINUTE }]);
eq("校验：显式终点等于时间轴时长只作提示", explicitEnd.valid, true);
eq("校验：显式终点交给后端根据实际文件时长核实", explicitEnd.warnings.length, 1);

const uncSource = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "\\\\NAS\\Media\\Split",
  outputs: validOutputs,
});
eq("校验：UNC 绝对路径 valid", uncSource.valid, true);

const emptyName = validateSplitPlan({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [{ ...validOutputs[0], fileName: "   " }],
});
eq("校验：空文件名 invalid", emptyName.valid, false);
includes("校验：空文件名提示", emptyName.errors.join(" "), "文件名为空");

const request = buildMkvSplitRequest({
  sourceMkv: " D:\\Rips\\SHOW.mkv ",
  outputDir: " D:\\Rips\\Split ",
  outputs: validOutputs,
  totalDurationNs: 72 * MINUTE,
  overwrite: true,
});
eq("请求：源 trim", request.sourceMkv, "D:\\Rips\\SHOW.mkv");
eq("请求：输出目录 trim", request.outputDir, "D:\\Rips\\Split");
eq("请求：输出段数", request.segments.length, 3);
eq(
  "请求：文件名保持",
  request.segments.map((segment) => segment.fileName),
  ["SHOW_VOL1 - E01.mkv", "SHOW_VOL1 - E02.mkv", "SHOW_VOL1 - E03.mkv"],
);
eq("请求：totalDurationNs", request.totalDurationNs, 72 * MINUTE);
eq("请求：overwrite", request.overwrite, true);
eq(
  "请求：range 原样复制",
  request.segments[0].ranges,
  [{ startNs: 0, endNs: 5 * 4.8 * MINUTE }],
);

const requestDefault = buildMkvSplitRequest({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: validOutputs,
});
eq("请求：totalDurationNs 缺省 null", requestDefault.totalDurationNs, null);
eq("请求：overwrite 缺省 false", requestDefault.overwrite, false);

const requestSanitizes = buildMkvSplitRequest({
  sourceMkv: "D:\\Rips\\SHOW.mkv",
  outputDir: "D:\\Rips\\Split",
  outputs: [
    {
      ...validOutputs[0],
      fileName: "Bad:Name",
      ranges: [],
    },
  ],
});
eq("请求：文件名再次清理", requestSanitizes.segments[0].fileName, "BadName.mkv");
eq(
  "请求：空 ranges 回退整段",
  requestSanitizes.segments[0].ranges,
  [{ startNs: validOutputs[0].startNs, endNs: validOutputs[0].endNs }],
);

eq("错误码：提取", mkvSplitErrorCode("[MKVMERGE_FAILED] boom"), "MKVMERGE_FAILED");
eq("错误码：无码", mkvSplitErrorCode("纯文本错误"), null);
eq("错误码：未知码提示 null", describeMkvSplitError("[SOMETHING_NEW] boom"), null);
eq("错误码：无码提示 null", describeMkvSplitError("纯文本错误"), null);
includes(
  "提示：mkvmerge 未找到",
  describeMkvSplitError("[MKVMERGE_NOT_FOUND] x"),
  "MKVToolNix",
);
includes(
  "提示：目标已存在",
  describeMkvSplitError("[MKV_SPLIT_EXISTS] x"),
  "允许覆盖",
);
includes("提示：no-op", describeMkvSplitError("[MKV_SPLIT_NOOP] x"), "没有实际效果");
includes("提示：取消", describeMkvSplitError("[MKV_SPLIT_CANCELLED] x"), "已取消");
includes("提示：失败", describeMkvSplitError("[MKVMERGE_FAILED] x"), "磁盘空间");
includes("提示：不支持拆分的轨道", describeMkvSplitError("[MKV_SPLIT_UNSUPPORTED_TRACK] x"), "章节导航");
includes("提示：运行中", describeMkvSplitError("[MKV_SPLIT_RUNNING] x"), "已有分割任务");

// 连播盘表仅给出集号范围，时间轴仍由原始章点决定。
{
  const guide = { titleId: 0, kind: "Episode", name: "连续播放", season: 2, episode: 5, endEpisode: 7, chapterNames: [] };
  eq("盘表提供季、起始集和结束集", guideEpisodeRange(guide), { season: 2, episode: 5, endEpisode: 7, count: 3 });
  eq("特别篇允许第 0 季", guideEpisodeRange({ ...guide, season: 0 })?.season, 0);
  eq("无盘表时无建议", guideEpisodeRange(null), null);
  for (const change of [
    { kind: "MainMovie" }, { kind: "Bonus" }, { season: null }, { season: -1 }, { season: 10000 },
    { episode: 0 }, { episode: 1.5 }, { episode: null }, { endEpisode: 4 }, { endEpisode: 5 },
    { endEpisode: null }, { endEpisode: NaN }, { endEpisode: 270 }, { episode: 9998, endEpisode: 10000 },
  ]) {
    const wrong = { ...guide, ...change };
    check("单集、花絮、无效范围不猜集号或切点",
      guideEpisodeRange(wrong) === null && suggestGuideChapterCuts(animeScan, wrong) === null);
  }
  eq("按确认的 3 集范围定位实际章点", suggestGuideChapterCuts(animeScan, guide), [5, 10]);
  eq("分集可忽略末尾结束标记", suggestGuideChapterCuts(makeAnimeScan({ trailingEndMark: true }), guide), [5, 10]);
  eq("原始章数冲突不自动裁剪", suggestGuideChapterCuts(animeScan, { ...guide, chapterNames: ["a", "b"] }), null);
  eq("未命名但完整的盘表允许给出切点", suggestGuideChapterCuts(animeScan, { ...guide, chapterNames: Array(15).fill("") }), [5, 10]);
  eq("不能整除时不得四舍五入切章", suggestGuideChapterCuts(makeAnimeScan({ chapterCount: 14 }), guide), null);
  eq("章数少于集数时不给出切点", suggestGuideChapterCuts(makeAnimeScan({ chapterCount: 2 }), guide), null);
  eq("未知时长保留编号但不建议切点", suggestGuideChapterCuts({ ...animeScan, totalDurationNs: 0 }, guide), null);
  const checkStarts = (minutes: number[]) => suggestGuideChapterCuts(makeScan({
    totalDurationNs: 72 * MINUTE, chapters: makeChapterStarts(minutes.map((value) => value * MINUTE)),
  }), guide);
  eq("真实章点的时长不合理，拒绝把短花絮当作一集", checkStarts([0, 2, 4, 32, 51, 60]), null);
  eq("不能用重复章点生成错误分割", checkStarts([0, 2, 24, 24, 48, 50]), null);
  const mkvPath = "/rips/Series.mkv";
  const mkv = makeScan({
    source: mkvPath, playlistPath: mkvPath, timestampSource: "mkv", playlistId: null,
    embeddedNames: ["", "", "", "", "", ""], totalDurationNs: 72 * MINUTE,
    chapters: makeChapterStarts([SECOND, 10 * MINUTE, 23 * MINUTE, 36 * MINUTE, 47 * MINUTE, 61 * MINUTE]),
  });
  eq("内嵌时间轴默认使用章节模式", chooseDefaultSplitMode(mkv), "chapters");
  const cuts = suggestGuideChapterCuts(mkv, guide);
  eq("真实章点相近但并非精确均分", cuts, [2, 4]);
  const segments = buildChapterCutPlan(mkv, cuts ?? []);
  eq("首段包含未标章的片头，其余切点严格使用真实时间", segments.map(({ startNs, endNs }) => [startNs, endNs]),
    [[0, 23 * MINUTE], [23 * MINUTE, 47 * MINUTE], [47 * MINUTE, null]]);
  const naming = { preset: "stem_s01e" as const, stem: "Series", startEpisode: 5, season: 2 };
  const outputs = resolveSplitOutputs(segments, naming);
  eq("连播集号按用户采用的季和起始集递增", outputs.map((output) => output.fileName),
    ["Series - S02E05.mkv", "Series - S02E06.mkv", "Series - S02E07.mkv"]);
  const input = { sourceMkv: mkvPath, outputDir: "/split", totalDurationNs: mkv.totalDurationNs };
  check("已采用真实章点的计划通过原校验", validateSplitPlan({ ...input, outputs }).valid);
  const intact = resolveSplitOutputs(buildChapterCutPlan(mkv, []), naming);
  check("首章不在零点也必须明确切分，避免静默裁掉片头", validateSplitPlan({ ...input, outputs: intact }).needsCut);
}

/* ─── 手动切点与可选 TrueHD 起音 ───────────────────────────────────────── */
{
  eq("时钟输入保留 9 位小数", parseManualTime(" 04:23:59.000000001 "), 15839 * SECOND + 1);
  eq("可粘贴未补零的小时", parseManualTime(" 1:02:03.000000009 "), 3723 * SECOND + 9);
  eq("输入纯秒数时不经浮点秒", parseManualTime("8123.123456789"), 8123123456789);
  eq("1 位小数按十分之一秒换算", parseManualTime("3.1"), 3100000000);
  eq("长演出支持 3 位小时", parseManualTime("100:00:00"), 360000 * SECOND);
  eq("毫秒补零", formatManualTime(123 * SECOND), "00:02:03.000");
  eq("秒以下保留有效数字", formatManualTime(1234567000), "00:00:01.234567");
  for (const ns of [0, 1, 999999999, SECOND, 7199999999999, 15839000000001, 360000000000001, Number.MAX_SAFE_INTEGER]) {
    eq("时间往返 " + ns, parseManualTime(formatManualTime(ns)), ns);
  }
  for (const invalid of ["", "1.", ".5", "1:00", "0:1:00", "00:60:00", "00:00:60", "2:00:00.",
    "0.1234567890", "-1", "+5", "1e3", "12ms", "NaN", "Infinity", "9007199.254740992"]) {
    eq("拒绝不完整、越界或精度溢出 " + invalid, parseManualTime(invalid), null);
  }
  const totalDurationNs = 4 * 60 * MINUTE;
  const scan = makeScan({ timestampSource: "mkv", totalDurationNs });
  const naming = { preset: "stem_s01e" as const, stem: "Live", startEpisode: 7, season: 4 };
  const source = { sourceMkv: "/rips/Live.mkv", outputDir: "/split", totalDurationNs };
  const blank = manualStartsFromPlan([], totalDurationNs);
  const intact = resolveSplitOutputs(buildManualCutPlan(scan, blank), naming);
  check("无章 MKV 未加切点不得直接导出", validateSplitPlan({ ...source, outputs: intact }).needsCut);
  const cut = { id: "cut", startNs: 12345678912345, included: true };
  const plan = buildManualCutPlan(scan, [...blank, cut]);
  eq("手动范围首尾连续，最后到 EOF", plan.map((s) => [s.startNs, s.endNs, s.durationNs]),
    [[0, cut.startNs, cut.startNs], [cut.startNs, null, totalDurationNs - cut.startNs]]);
  const input = { ...source, outputs: resolveSplitOutputs(plan, naming) };
  check("手动切分复用原校验", validateSplitPlan(input).valid);
  const request = buildMkvSplitRequest(input);
  eq("手动导出保留命名、纳秒精度和 EOF，默认保护 TrueHD 起音", request, {
    sourceMkv: source.sourceMkv, outputDir: source.outputDir,
    segments: [
      { fileName: "Live - S04E07.mkv", ranges: [{ startNs: 0, endNs: cut.startNs }] },
      { fileName: "Live - S04E08.mkv", ranges: [{ startNs: cut.startNs, endNs: null }] },
    ],
    totalDurationNs, overwrite: false, trueHdPreroll: true,
  });
  eq("关闭时必须明确传 false", buildMkvSplitRequest({ ...input, trueHdPreroll: false }), { ...request, trueHdPreroll: false });
  eq("显式开启和默认一致", buildMkvSplitRequest({ ...input, trueHdPreroll: true }), request);
  for (const invalid of [-1, 0, 0.25, NaN, Infinity, totalDurationNs, totalDurationNs + 1]) {
    eq("导出计划拒绝非法手动切点 " + invalid, buildManualCutPlan(scan, [...blank, { ...cut, startNs: invalid }]), []);
  }
  for (const total of [0, -1, 1.2, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
    eq("缺少精确时长不创建手动轴 " + total, manualStartsFromPlan([], total), []);
  }
  eq("不能静默去重", buildManualCutPlan(scan, [...blank, cut, cut]), []);
  eq("不能乱序后默认重排", buildManualCutPlan(scan, [...blank, cut, { ...cut, startNs: 1 }]), []);
  eq("不能跳过首段", buildManualCutPlan(scan, [cut]), []);
  const original = buildChapterCutPlan(animeScan, [5, 10]);
  const seed = manualStartsFromPlan(original, animeScan.totalDurationNs);
  const imported = buildManualCutPlan(animeScan, seed);
  eq("继承真实章点与章节计数", imported.map((s) => [s.id, s.startNs, s.chapterCount]),
    original.map((s) => [s.id, s.startNs, s.chapterCount]));
  const moved = buildManualCutPlan(animeScan, seed.map((s, i) => i === 1 ? { ...s, startNs: s.startNs + 1 } : s));
  eq("微调时不改原切点、名称所用 ID 不变", moved.map((s) => [s.id, s.startNs]),
    original.map((s, i) => [s.id, s.startNs + (i === 1 ? 1 : 0)]));
  const gapped = buildPlayItemPlan(makeScan({ totalDurationNs, playitems: [
    makePlayItem({ index: 0, startNs: SECOND, durationNs: MINUTE }),
    makePlayItem({ index: 1, startNs: 2 * MINUTE, durationNs: 3 * SECOND }),
    makePlayItem({ index: 2, startNs: 3 * MINUTE, durationNs: MINUTE }),
  ] }));
  const restored = buildManualCutPlan(scan, manualStartsFromPlan(gapped, totalDurationNs));
  eq("片段间隙、未覆盖首尾、默认跳过的短段仍不导出",
    resolveSplitOutputs(restored, naming).map((o) => o.ranges), resolveSplitOutputs(gapped, naming).map((o) => o.ranges));
  eq("时间重叠不能擅自补齐", manualStartsFromPlan([gapped[0], gapped[0]], totalDurationNs), []);
}

/* ─── 输出 ─────────────────────────────────────────────────────────────── */

if (failures.length > 0) {
  for (const failure of failures) console.error(`  - ${failure}`);
  throw new Error(`FAILED mkvSplit ${failures.length}/${assertions}`);
}
console.log(`✓ mkvSplit 单测通过（${assertions} 条断言）`);
