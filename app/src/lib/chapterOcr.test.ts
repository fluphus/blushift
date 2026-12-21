/**
 * `app/src/lib/chapterOcr.ts` 纯函数单测。
 *
 * 运行：`node app/src/lib/chapterOcr.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；本文件与被测模块均无运行时依赖。）
 *
 * 覆盖：
 * - **删除**单最长主轨启发式后：目标标题候选过滤（任何 `sourceMpls + chapters>1`）；
 * - 默认建议：单选标题 / 唯一候选 / MKV 文件名匹配（动画多集）/ 最长兜底（仅建议）/ OVA 多短标题；
 * - MKV 结果行映射（每个 `.mkv` 行独立建议、非 MKV 排除）；
 * - 无候选原因；目标标题下拉文案；建议来源文案；
 * - 章节扫描来源映射（盘符 / ISO / BDMV / dev / 空值）；
 * - OCR 候选 → 可编辑行合并（重新 OCR 保留手动修改、候选缺失兜底、行数跟随 MPLS）；
 * - 恢复候选名 / 手动修改计数 / 写入请求（时间只透传 MPLS startNs）；
 * - MPLS 时间格式化（h:mm:ss.mmm）与错误提示映射 / 语言 / `.mkv` 输出识别 / 扫描摘要。
 */

import {
  CHAPTER_OCR_ENGINES,
  CHAPTER_OCR_LANGUAGES,
  CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT,
  DEFAULT_CHAPTER_OCR_ENGINE,
  DEFAULT_CHAPTER_OCR_LANGUAGE,
  TRAILING_END_MARK_THRESHOLD_NS,
  applyBatchPasteNames,
  buildChapterApplyPayload,
  buildChapterOcrRows,
  buildChapterRowsFromScanAndOcr,
  buildManualChapterRows,
  chapterCandidateSourceLabel,
  chapterErrorCode,
  chapterGuideForTarget,
  chapterMkvOutputs,
  chapterOcrEngineHint,
  chapterOcrEngineLabel,
  chapterOcrEngineResultDetail,
  chapterOcrLanguageLabel,
  chapterOcrMkvRows,
  chapterOcrResultEngineLabel,
  chapterOcrSuggestionLabel,
  chapterOcrTargetTitles,
  chapterScanSummary,
  chapterTitleMplsLabel,
  chapterTitleOptionLabel,
  describeChapterOcrError,
  describeChapterOcrLanguageUsage,
  describeChapterOcrTargetsUnavailable,
  describePaddleBytes,
  describePaddleInstallResult,
  editedChapterRowCount,
  fallbackChapterName,
  fillChapterGuideNames,
  fillEmptyAndPlaceholderDefaults,
  formatChapterTimestamp,
  formatPaddleBytes,
  isChapterOcrEngine,
  isChapterOcrLanguage,
  isChapterOcrTargetTitle,
  isChapterPlayerNotRunning,
  isMkvOutput,
  chapterWarnings,
  isPlaceholderChapterName,
  matchTitleForMkvFileName,
  mergeChapterRowsWithOcr,
  moveChapterName,
  renumberDefaultNames,
  chapterNamesForSplit,
  chapterSplitNameSources,
  sameChapterTimeline,
  isChapterScanFor,
  isLocalChapterMkv,
  looksLikeEpisodeMenu,
  menuLineName,
  orderedOcrCandidates,
  paddleDownloadApproxMegabytes,
  paddleDownloadButtonLabel,
  paddleOcrSourceLabel,
  planChapterOcrEngine,
  resetChapterRowToCandidate,
  resolveChapterScanSource,
  suggestChapterOcrTarget,
  summarizePaddleOcrStatus,
  validateChapterRows,
} from "./chapterOcr.ts";
import type {
  ChapterOcrMkvRowsInput,
  ChapterOcrRow,
  ChapterOcrTargetSuggestionInput,
} from "./chapterOcr.ts";
import type {
  BdRipOutputDto,
  BdTitleDto,
  ChapterCandidateDto,
  ChapterMarkDto,
  ChapterOcrDto,
  ChapterScanDto,
  PaddleOcrStatusDto,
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

function makeTitle(overrides: Partial<BdTitleDto> & { id: number }): BdTitleDto {
  const { id, ...rest } = overrides;
  return {
    id,
    name: null,
    durationSeconds: 600,
    durationRaw: null,
    durationLabel: "0:10:00",
    sizeBytes: null,
    sizeString: null,
    chapters: 8,
    sourceMpls: 1,
    sourceMplsRaw: "00001.mpls",
    segmentMap: null,
    outputName: null,
    suspectedFake: false,
    fakeReasons: [],
    fakeReports: [],
    videoStreams: 1,
    audioStreams: 1,
    subtitleStreams: 0,
    videoResolution: "1080p",
    videoCodec: "AVC",
    ...rest,
  };
}

function makeOutput(overrides: Partial<BdRipOutputDto> & { path: string }): BdRipOutputDto {
  return {
    path: overrides.path,
    fileName: overrides.fileName ?? overrides.path.split(/[\\/]/).pop() ?? "output.mkv",
    sizeBytes: overrides.sizeBytes ?? 1_000_000,
  };
}

function makeChapters(count: number): ChapterMarkDto[] {
  return Array.from({ length: count }, (_, index) => ({
    index,
    startNs: index * 300_000_000_000,
    durationNs: 300_000_000_000,
  }));
}

function makeCandidates(names: readonly string[]): ChapterCandidateDto[] {
  return names.map((name, index) => ({
    index,
    name,
    source: index === names.length - 1 && name.startsWith("Chapter ") ? "fallback" : "number_label",
    label: name.startsWith("Chapter ") ? null : index + 1,
    lineText: name,
    x: 100,
    y: 100 + index * 40,
    width: 180,
    height: 24,
    padded: name.startsWith("Chapter "),
  }));
}

/* 电影 / 演唱会单标题（常见：一个最长正片 + 若干花絮）。 */
const MOVIE = makeTitle({
  id: 2,
  durationSeconds: 7200,
  durationLabel: "2:00:00",
  chapters: 12,
  sourceMpls: 800,
  sourceMplsRaw: "00800.mpls",
  outputName: "The_Matrix_t00.mkv",
});
const CONCERT = makeTitle({
  id: 3,
  name: "Live Concert",
  durationSeconds: 5400,
  durationLabel: "1:30:00",
  chapters: 24,
  sourceMpls: 801,
  sourceMplsRaw: "00801.mpls",
  outputName: "Live_Concert_t00.mkv",
});
/* 动画 BD 多集：每集一个标题/MKV，时长彼此接近，最长启发式没有意义。 */
const EP1 = makeTitle({
  id: 11,
  name: "第 1 集",
  durationSeconds: 1400,
  durationLabel: "0:23:20",
  chapters: 4,
  sourceMpls: 811,
  sourceMplsRaw: "00811.mpls",
  outputName: "A1_t00.mkv",
});
const EP2 = makeTitle({
  id: 12,
  name: "第 2 集",
  durationSeconds: 1420,
  durationLabel: "0:23:40",
  chapters: 4,
  sourceMpls: 812,
  sourceMplsRaw: "00812.mpls",
  outputName: "A2_t02.mkv",
});
/* OVA：多个短标题，最长的并不一定是用户正在写的那一行。 */
const OVA_LONG = makeTitle({
  id: 21,
  name: "OVA 1",
  durationSeconds: 900,
  durationLabel: "0:15:00",
  chapters: 3,
  sourceMpls: 821,
  sourceMplsRaw: "00821.mpls",
  outputName: "OVA1_t00.mkv",
});
const OVA_SHORT = makeTitle({
  id: 22,
  name: "OVA 2",
  durationSeconds: 600,
  durationLabel: "0:10:00",
  chapters: 2,
  sourceMpls: 822,
  sourceMplsRaw: "00822.mpls",
  outputName: "OVA2_t00.mkv",
});
/* 不可作为目标的标题：无 MPLS / 单章节 / 章节数未知。 */
const NO_MPLS = makeTitle({
  id: 31,
  durationSeconds: 9999,
  durationLabel: "2:46:39",
  chapters: 12,
  sourceMpls: null,
  sourceMplsRaw: null,
  outputName: "NoMpls_t00.mkv",
});
const ONE_CHAPTER = makeTitle({
  id: 32,
  durationSeconds: 500,
  durationLabel: "0:08:20",
  chapters: 1,
  sourceMpls: 832,
  sourceMplsRaw: "00832.mpls",
  outputName: "One_t00.mkv",
});
const UNKNOWN_CHAPTERS = makeTitle({
  id: 33,
  durationSeconds: 400,
  durationLabel: "0:06:40",
  chapters: null,
  sourceMpls: 833,
  sourceMplsRaw: "00833.mpls",
  outputName: "Unknown_t00.mpls",
});

function suggestionInput(
  overrides: Partial<ChapterOcrTargetSuggestionInput> = {},
): ChapterOcrTargetSuggestionInput {
  return {
    titles: [MOVIE, CONCERT, EP1, EP2, NO_MPLS, ONE_CHAPTER, UNKNOWN_CHAPTERS],
    selected: new Set([MOVIE.id]),
    mkvPath: "D:\\Rips\\The_Matrix_t00.mkv",
    ...overrides,
  };
}

function mkvRowsInput(overrides: Partial<ChapterOcrMkvRowsInput> = {}): ChapterOcrMkvRowsInput {
  return {
    outputs: [
      makeOutput({ path: "D:\\Rips\\A1_t00.mkv", fileName: "A1_t00.mkv" }),
      makeOutput({ path: "D:\\Rips\\A2_t02.mkv", fileName: "A2_t02.mkv" }),
      makeOutput({ path: "D:\\Rips\\notes.txt", fileName: "notes.txt" }),
    ],
    titles: [MOVIE, CONCERT, EP1, EP2],
    ...overrides,
  };
}

/* ─── 目标标题候选过滤（任何 sourceMpls + chapters>1）──────────────────── */

eq(
  "候选过滤：排除无 MPLS/单章节/未知章节",
  chapterOcrTargetTitles([MOVIE, NO_MPLS, ONE_CHAPTER, UNKNOWN_CHAPTERS, CONCERT]).map(
    (title) => title.id,
  ),
  [2, 3],
);
eq(
  "候选过滤：动画多集全部可选",
  chapterOcrTargetTitles([EP1, EP2]).map((title) => title.id),
  [11, 12],
);
eq(
  "候选过滤：OVA 多短标题全部可选",
  chapterOcrTargetTitles([OVA_SHORT, OVA_LONG]).map((title) => title.id),
  [22, 21],
);
eq("候选过滤：未探测返回空", chapterOcrTargetTitles(null), []);
eq("候选过滤：空列表返回空", chapterOcrTargetTitles([]), []);
check("候选判定：有 MPLS 且多章节", isChapterOcrTargetTitle(MOVIE));
check("候选判定：无 MPLS 排除", !isChapterOcrTargetTitle(NO_MPLS));
check("候选判定：单章节排除", !isChapterOcrTargetTitle(ONE_CHAPTER));
check("候选判定：章节数未知排除", !isChapterOcrTargetTitle(UNKNOWN_CHAPTERS));

/* ─── 默认建议（仅预填，可改；不再作为启用门槛）────────────────────────── */

const selectedSuggestion = suggestChapterOcrTarget(
  suggestionInput({ selected: new Set([CONCERT.id]), mkvPath: "D:\\Rips\\anything.mkv" }),
);
eq("建议：单选标题优先", selectedSuggestion.title?.id, 3);
eq("建议：单选来源", selectedSuggestion.source, "selected");

const selectedNonCandidate = suggestChapterOcrTarget(
  suggestionInput({
    titles: [MOVIE, CONCERT, EP1, EP2, NO_MPLS],
    selected: new Set([NO_MPLS.id]),
    mkvPath: "D:\\Rips\\A2_t02.mkv",
  }),
);
eq("建议：单选非候选 → 文件名匹配", selectedNonCandidate.title?.id, 12);
eq("建议：单选非候选来源", selectedNonCandidate.source, "filename");

const filenameSuggestion = suggestChapterOcrTarget(
  suggestionInput({
    selected: new Set([EP1.id, EP2.id]),
    mkvPath: "D:\\Rips\\A2_t02.mkv",
  }),
);
eq("建议：动画多选 → 文件名匹配对应集", filenameSuggestion.title?.id, 12);
eq("建议：文件名来源", filenameSuggestion.source, "filename");

const nameMatchSuggestion = suggestChapterOcrTarget(
  suggestionInput({
    titles: [{ ...CONCERT, outputName: null }, EP1],
    selected: new Set(),
    mkvPath: "D:\\Rips\\Live_Concert_t00.mkv",
  }),
);
eq("建议：outputName 缺失时按标题名匹配", nameMatchSuggestion.title?.id, 3);
eq("建议：标题名匹配来源", nameMatchSuggestion.source, "filename");
eq("建议：只有标题名对应时需要确认", nameMatchSuggestion.needsConfirm, true);

const longestSuggestion = suggestChapterOcrTarget(
  suggestionInput({
    titles: [EP1, EP2],
    selected: new Set([EP1.id, EP2.id]),
    mkvPath: "D:\\Rips\\unknown.mkv",
  }),
);
eq("建议：文件名不匹配 → 最长兜底", longestSuggestion.title?.id, 12);
eq("建议：最长兜底来源", longestSuggestion.source, "longest");

const onlySuggestion = suggestChapterOcrTarget(
  suggestionInput({ titles: [EP2], selected: new Set(), mkvPath: "D:\\Rips\\x.mkv" }),
);
eq("建议：唯一候选", onlySuggestion.title?.id, 12);
eq("建议：唯一候选来源", onlySuggestion.source, "only");

const ovaSuggestion = suggestChapterOcrTarget(
  suggestionInput({
    titles: [OVA_LONG, OVA_SHORT],
    selected: new Set([OVA_LONG.id, OVA_SHORT.id]),
    mkvPath: "D:\\Rips\\OVA2_t00.mkv",
  }),
);
eq("建议：OVA 多短标题按文件名选（非全局最长）", ovaSuggestion.title?.id, 22);
eq("建议：OVA 来源", ovaSuggestion.source, "filename");

const noCandidateSuggestion = suggestChapterOcrTarget(
  suggestionInput({ titles: [NO_MPLS, ONE_CHAPTER, UNKNOWN_CHAPTERS], selected: new Set() }),
);
eq("建议：无候选 title", noCandidateSuggestion.title, null);
eq("建议：无候选 source", noCandidateSuggestion.source, null);

const nullTitlesSuggestion = suggestChapterOcrTarget(suggestionInput({ titles: null }));
eq("建议：未探测标题 → null", nullTitlesSuggestion.title, null);

const noDurationSuggestion = suggestChapterOcrTarget(
  suggestionInput({
    titles: [
      makeTitle({ id: 41, durationSeconds: null, chapters: 3, sourceMpls: 900 }),
      makeTitle({ id: 42, durationSeconds: null, chapters: 3, sourceMpls: 901 }),
    ],
    selected: new Set(),
    mkvPath: "D:\\Rips\\unknown.mkv",
  }),
);
eq("建议：全部无时长 → 首个候选", noDurationSuggestion.title?.id, 41);
eq("建议：无时长兜底来源", noDurationSuggestion.source, "longest");

/* ─── 文件名匹配辅助 ──────────────────────────────────────────────────── */

eq(
  "文件名匹配 outputName 精确",
  matchTitleForMkvFileName([EP1, EP2], "D:\\Rips\\A2_t02.mkv")?.id,
  12,
);
eq(
  "文件名匹配 大小写/扩展名不敏感",
  matchTitleForMkvFileName([MOVIE], "d:\\rips\\the_matrix_t00.MKV")?.id,
  2,
);
eq(
  "文件名匹配 标题名包含",
  matchTitleForMkvFileName([{ ...CONCERT, outputName: null }], "Live_Concert_t00.mkv")?.id,
  3,
);
eq("文件名匹配 无匹配返回 null", matchTitleForMkvFileName([EP1, EP2], "unknown.mkv"), null);
const namedEp1 = { ...EP1, name: "EP1", outputName: null };
const namedEp10 = { ...EP2, name: "EP10", outputName: null };
eq("文件名匹配 EP1 不是 EP10 的完整词", matchTitleForMkvFileName([namedEp1], "Season_EP10.mkv"), null);
eq(
  "文件名匹配 EP10 只命中 EP10",
  matchTitleForMkvFileName([namedEp1, namedEp10], "Season_EP10_t00.mkv")?.id,
  namedEp10.id,
);
eq(
  "文件名匹配 保持 MakeMKV 输出名中的分隔符",
  matchTitleForMkvFileName([{ ...EP1, outputName: "Ep-10.mkv" }], "Ep1-0.mkv"),
  null,
);

/* ─── 建议来源文案 / 无候选原因 / 下拉文案 ─────────────────────────────── */

eq("建议文案：单选", chapterOcrSuggestionLabel("selected"), "当前仅勾选 1 个标题");
eq("建议文案：唯一", chapterOcrSuggestionLabel("only"), "当前只有 1 个可命名章节的标题");
eq("建议文案：文件名", chapterOcrSuggestionLabel("filename"), "依据 MKV 文件名");
eq("建议文案：最长", chapterOcrSuggestionLabel("longest"), "建议核对最长标题");
eq("建议文案：null", chapterOcrSuggestionLabel(null), null);

includes("无候选原因：未探测", describeChapterOcrTargetsUnavailable(null), "读取视频列表");
includes("无候选原因：空列表", describeChapterOcrTargetsUnavailable([]), "为空");
includes(
  "无候选原因：条件不满足",
  describeChapterOcrTargetsUnavailable([NO_MPLS, ONE_CHAPTER, UNKNOWN_CHAPTERS]),
  "播放列表（MPLS）",
);
includes(
  "无候选原因：条件不满足（章节数）",
  describeChapterOcrTargetsUnavailable([NO_MPLS, ONE_CHAPTER]),
  "章节数",
);
eq("有候选时无原因", describeChapterOcrTargetsUnavailable([MOVIE, CONCERT]), null);

eq(
  "下拉文案：含 id/时长/章节/MPLS",
  chapterTitleOptionLabel(MOVIE),
  "#2 · 2:00:00 · 12 章 · 00800.mpls",
);
includes("下拉文案：含标题名", chapterTitleOptionLabel(CONCERT), "Live Concert");
includes("下拉文案：MPLS 原始串", chapterTitleOptionLabel(CONCERT), "00801.mpls");
eq(
  "MPLS 标签：无原始串补零",
  chapterTitleMplsLabel(makeTitle({ id: 51, sourceMpls: 12, sourceMplsRaw: null })),
  "00012.mpls",
);
eq(
  "MPLS 标签：未知",
  chapterTitleMplsLabel(makeTitle({ id: 52, sourceMpls: null, sourceMplsRaw: null })),
  "未知",
);

/* ─── MKV 结果行映射（每行独立建议）────────────────────────────────────── */

const mkvRows = chapterOcrMkvRows(mkvRowsInput());
eq("MKV 行：只保留 .mkv", mkvRows.length, 2);
eq("MKV 行：保持后端顺序", mkvRows.map((row) => row.mkvFileName), ["A1_t00.mkv", "A2_t02.mkv"]);
eq(
  "MKV 行：各自关联标题 id 和 MPLS",
  mkvRows.map((row) => row.target),
  [{ titleId: 11, sourceMpls: 811 }, { titleId: 12, sourceMpls: 812 }],
);
eq("MKV 行：完整路径绑定", mkvRows[1].mkvPath, "D:\\Rips\\A2_t02.mkv");

const noTitlesRows = chapterOcrMkvRows(mkvRowsInput({ titles: null }));
eq("MKV 行：未探测标题时无绑定", noTitlesRows.map((row) => row.target), [null, null]);

const singleMovieRows = chapterOcrMkvRows(
  mkvRowsInput({
    outputs: [makeOutput({ path: "D:\\Rips\\Renamed.mkv" })],
    titles: [MOVIE, CONCERT],
    titleAttempts: [{ titleId: MOVIE.id, status: "success" }, { titleId: CONCERT.id, status: "failed" }],
  }),
);
eq("MKV 行：单产物按成功的标题绑定，即使改名", singleMovieRows[0].target, { titleId: 2, sourceMpls: 800 });

const unmatchedRows = chapterOcrMkvRows(
  mkvRowsInput({
    outputs: [
      makeOutput({ path: "D:\\Rips\\x.mkv", fileName: "x.mkv" }),
      makeOutput({ path: "D:\\Rips\\y.mkv", fileName: "y.mkv" }),
    ],
    titles: [EP1, EP2],
  }),
);
eq("MKV 行：多产物不按时长猜测归属", unmatchedRows.map((row) => row.target), [null, null]);
eq("MKV 行：唯一可命名标题也可能属于别的产物", chapterOcrMkvRows(mkvRowsInput({
  titles: [EP2],
})).map((row) => row.target), [null, { titleId: 12, sourceMpls: 812 }]);
eq("MKV 行：未命名的标题保留实际抓取 id", chapterOcrMkvRows(mkvRowsInput({
  outputs: [makeOutput({ path: "NoMpls_t00.mkv" })],
  titles: [NO_MPLS, EP2],
  titleAttempts: [{ titleId: NO_MPLS.id, status: "success" }],
}))[0].target, { titleId: NO_MPLS.id, sourceMpls: null });
eq("MKV 行：输出名重复时无法绑定，包括不可命名的标题", chapterOcrMkvRows(mkvRowsInput({
  outputs: [makeOutput({ path: "A2_t02.mkv" })],
  titles: [{ ...NO_MPLS, outputName: "A2_t02.mkv" }, EP2],
}))[0].target, null);
eq("MKV 行：多文件不会绑定失败标题的同名输出", chapterOcrMkvRows(mkvRowsInput({
  titleAttempts: [
    { titleId: EP1.id, status: "failed" },
    { titleId: EP2.id, status: "success" },
    { titleId: MOVIE.id, status: "success" },
  ],
})).map((row) => row.target), [null, { titleId: 12, sourceMpls: 812 }]);

/* ─── 抓取来源映射 ─────────────────────────────────────────────────────── */

eq("光盘来源", resolveChapterScanSource({ sourceKind: "disc", drive: "G", sourceValue: "" }), {
  source: "G",
  supported: true,
  reason: null,
});
eq(
  "光盘来源带冒号",
  resolveChapterScanSource({ sourceKind: "disc", drive: "G:", sourceValue: "" }),
  { source: "G", supported: true, reason: null },
);
const noDrive = resolveChapterScanSource({ sourceKind: "disc", drive: " ", sourceValue: "" });
eq("无光驱不支持", noDrive.supported, false);
includes("无光驱原因", noDrive.reason, "选择光驱");

eq(
  "ISO 直传",
  resolveChapterScanSource({ sourceKind: "iso", drive: "G", sourceValue: " D:\\disc.iso " }),
  { source: "D:\\disc.iso", supported: true, reason: null },
);
const emptyIso = resolveChapterScanSource({ sourceKind: "iso", drive: "", sourceValue: "" });
eq("空 ISO 不支持", emptyIso.supported, false);
includes("空 ISO 原因", emptyIso.reason, "ISO");

eq(
  "BDMV 目录直传",
  resolveChapterScanSource({ sourceKind: "file", drive: "", sourceValue: "D:\\disc\\BDMV" }),
  { source: "D:\\disc\\BDMV", supported: true, reason: null },
);
const emptyFile = resolveChapterScanSource({ sourceKind: "file", drive: "", sourceValue: "" });
eq("空 BDMV 不支持", emptyFile.supported, false);
includes("空 BDMV 原因", emptyFile.reason, "BDMV");

const devSource = resolveChapterScanSource({
  sourceKind: "dev",
  drive: "",
  sourceValue: "\\\\.\\G:",
});
eq("dev 来源不支持", devSource.supported, false);
includes("dev 来源原因", devSource.reason, "OS 设备路径");
eq("Windows WebUI 来源使用服务器绝对根路径", resolveChapterScanSource({
  sourceKind: "disc", drive: "G", sourceValue: "", webUi: true,
}).source, "G:\\");
for (const device of ["sr0", "/dev/sr0", "SR1"]) {
  const rawDrive = resolveChapterScanSource({ sourceKind: "disc", drive: device, sourceValue: "" });
  eq(`${device} 需要挂载`, rawDrive.supported, false);
  includes(`${device} 挂载路径示例`, rawDrive.reason, "/mnt/bluray");
  includes(`${device} 改用目录来源`, rawDrive.reason, "BDMV/PLAYLIST");
}
includes("Linux dev 来源给出挂载提示", resolveChapterScanSource({
  sourceKind: "dev", drive: "", sourceValue: "/dev/sr0",
}).reason, "挂载 /dev/sr0");

/* ─── OCR 候选 → 可编辑行（手动修改保留）──────────────────────────────── */

const chapters = makeChapters(3);
const firstCandidates = makeCandidates(["Opening", "The Journey", "Chapter 3"]);
const firstRows = mergeChapterRowsWithOcr({ chapters, candidates: firstCandidates });
eq("首次 OCR 行数", firstRows.length, 3);
eq("首次第 1 行名", firstRows[0].name, "Opening");
eq("首次第 2 行名", firstRows[1].name, "The Journey");
eq("首次第 3 行兜底名", firstRows[2].name, "Chapter 3");
eq("首次无手动修改", editedChapterRowCount(firstRows), 0);
eq("首次时间来自 MPLS", firstRows[1].startNs, chapters[1].startNs);
eq("首次候选来源", firstRows[1].candidateSource, "number_label");

const editedRows: ChapterOcrRow[] = firstRows.map((row) =>
  row.index === 1 ? { ...row, name: "第二幕", edited: true } : row,
);
eq("手动修改计数", editedChapterRowCount(editedRows), 1);

const reCandidates = makeCandidates(["Prologue", "The Journey II", "Chapter 3"]);
const reRows = mergeChapterRowsWithOcr({
  chapters,
  candidates: reCandidates,
  previous: editedRows,
});
eq("重新 OCR 保留手动修改", reRows[1].name, "第二幕");
eq("重新 OCR 手动标记保留", reRows[1].edited, true);
eq("重新 OCR 更新未编辑行", reRows[0].name, "Prologue");
eq("重新 OCR 未编辑行标记", reRows[0].edited, false);
eq("重新 OCR 更新候选名", reRows[1].candidateName, "The Journey II");

const restored = resetChapterRowToCandidate(reRows[1]);
eq("恢复候选名", restored.name, "The Journey II");
eq("恢复后清除手动标记", restored.edited, false);

const fallbackEditedRow: ChapterOcrRow = {
  ...firstRows[2],
  name: "手填尾章",
  edited: true,
  padded: false,
};
const fallbackRestored = resetChapterRowToCandidate(fallbackEditedRow);
eq("恢复兜底候选名", fallbackRestored.name, "Chapter 3");
eq("恢复兜底候选仍标记待核对", fallbackRestored.padded, true);

const fallbackRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(0),
  candidates: firstCandidates,
  previous: editedRows,
});
eq("MPLS 无章节 → 行数归零", fallbackRows.length, 0);

const missingCandidateRows = mergeChapterRowsWithOcr({
  chapters,
  candidates: [firstCandidates[0]],
});
eq("缺候选行兜底", missingCandidateRows[1].name, "Chapter 2");
eq("缺候选行来源 null", missingCandidateRows[1].candidateSource, null);

const reorderedCandidates: ChapterCandidateDto[] = [
  { ...firstCandidates[2], index: 2 },
  { ...firstCandidates[0], index: 0 },
  { ...firstCandidates[1], index: 1 },
];
const reorderedRows = mergeChapterRowsWithOcr({ chapters, candidates: reorderedCandidates });
eq("候选按 index 对齐", reorderedRows[1].name, "The Journey");

eq("兜底名 1 基", fallbackChapterName(0), "Chapter 1");
check("占位名识别 Chapter N", isPlaceholderChapterName("Chapter 12"));
check("占位名识别大小写/空格", isPlaceholderChapterName("  chapter  3 "));
check("真实名称不是占位名", !isPlaceholderChapterName("Opening"));
eq("候选来源文案", chapterCandidateSourceLabel("number_label"), "数字标签");
eq("候选来源文案 fallback", chapterCandidateSourceLabel("fallback"), "兜底名");
eq("候选来源文案空", chapterCandidateSourceLabel(null), "手动");

/* ─── 写入 MKV 请求体（时间只能来自 MPLS）─────────────────────────────── */

const payload = buildChapterApplyPayload([
  { ...editedRows[0], name: "  开场  " },
  editedRows[1],
  { ...editedRows[2], name: "   ", startNs: 123_456_789 },
]);
eq("写入名称 trim", payload[0].name, "开场");
eq("写入保留手动名", payload[1].name, "第二幕");
eq("写入空名不静默兜底", payload[2].name, "");
eq("写入时间来自 MPLS（第 1 行）", payload[0].startNs, chapters[0].startNs);
eq("写入时间来自 MPLS（空名行）", payload[2].startNs, 123_456_789);

/* ─── 时间格式化（只展示 MPLS ns）────────────────────────────────────── */

eq("时间 0", formatChapterTimestamp(0), "0:00:00.000");
eq("时间 4.5s", formatChapterTimestamp(4_500_000_000), "0:00:04.500");
eq("时间 1:02:03.456", formatChapterTimestamp(3_723_456_789_000), "1:02:03.456");
eq("时间亚毫秒向下取整", formatChapterTimestamp(1_999_999), "0:00:00.001");
eq("时间非法负数", formatChapterTimestamp(-1), "—");
eq("时间非法 NaN", formatChapterTimestamp(Number.NaN), "—");

/* ─── 扫描 DTO 便捷入口 + 摘要 ─────────────────────────────────────────── */

const scan: ChapterScanDto = {
  source: "G",
  playlistPath: "G:\\BDMV\\PLAYLIST\\00800.mpls",
  iso: false,
  playlistId: "00800",
  playlistVersion: "0200",
  autoSelected: false,
  playlistsScanned: 1,
  playitemCount: 1,
  multiSegment: false,
  seamlessConnection: false,
  totalDurationNs: 7_200_000_000_000,
  playitems: [],
  chapters,
  marksTotal: 3,
  marksIgnored: 0,
  candidates: [],
  warnings: [],
  timestampSource: "mpls",
};

const ocr: ChapterOcrDto = {
  imagePath: "C:\\cache\\menu.png",
  language: "en-US",
  engine: "windows",
  engineDetail: "Windows.Media.Ocr（PowerShell 5.1/WinRT 投影；语言包：en-US）",
  width: 1920,
  height: 1080,
  lineCount: 3,
  count: 3,
  lines: [],
  candidates: firstCandidates,
  warnings: [],
};

const cells = makeCandidates(["甲", "乙", "丙", "丁"]).map((item) => ({ ...item, label: null, source: "text" }));
const grid: ChapterOcrDto = {
  ...ocr,
  candidates: cells.slice(0, 3),
  readingOrder: "row-ltr",
  layout: { cells, orders: {
    "row-ltr": [0, 1, 2], "row-rtl": [1, 0, 3], "column-ltr": [0, 2, 1], "column-rtl": [1, 3, 0],
  } },
};
for (const [order, names] of [
  ["row-ltr", "甲乙丙"], ["row-rtl", "乙甲丁"], ["column-ltr", "甲丙乙"], ["column-rtl", "乙丁甲"],
] as const) {
  const result = orderedOcrCandidates(grid, order);
  eq(`无编号先排后截断 ${order}`, result.map((item) => item.name).join(""), names);
  eq(`索引不变 ${order}`, result.map((item) => item.index).join(""), "012");
}
eq("旧版本顺序不变", orderedOcrCandidates(ocr, "row-rtl"), ocr.candidates);
eq("编号不受版式影响", orderedOcrCandidates({ ...grid, readingOrder: "numbered" }, "column-rtl"), grid.candidates);
eq("排版不改原候选", grid.candidates[0].name, "甲");
const fromDtoRows = buildChapterRowsFromScanAndOcr(scan, ocr);
eq("DTO 便捷入口行数", fromDtoRows.length, 3);
eq("DTO 便捷入口名称", fromDtoRows[0].name, "Opening");
eq("DTO 便捷入口时间", fromDtoRows[2].startNs, chapters[2].startNs);
eq("时间来源标记 mpls", scan.timestampSource, "mpls");
includes("扫描摘要章节数", chapterScanSummary(scan), "3 个章节");
includes("扫描摘要时间", chapterScanSummary(scan), "2:00:00.000");
includes("扫描摘要播放列表", chapterScanSummary(scan), "00800.mpls");
includes("扫描摘要单段", chapterScanSummary(scan), "单段");

/* ─── 语言 / `.mkv` / 错误提示 ─────────────────────────────────────────── */

eq("默认语言", DEFAULT_CHAPTER_OCR_LANGUAGE, "en-US");
eq("支持语言数量", CHAPTER_OCR_LANGUAGES.length, 4);
check("zh-Hans-CN 受支持", isChapterOcrLanguage("zh-Hans-CN"));
check("非法语言不受支持", !isChapterOcrLanguage("fr-FR"));
eq("语言标签", chapterOcrLanguageLabel("ja"), "日语（ja）");
eq("未知语言标签原样", chapterOcrLanguageLabel("fr-FR"), "fr-FR");

const upperMkv = makeOutput({ path: "D:\\Rips\\Movie.MKV", fileName: "Movie.MKV" });
check("大写 .MKV 识别", isMkvOutput(upperMkv));
eq("mkv 输出过滤", chapterMkvOutputs([
  makeOutput({ path: "D:\\a.mkv", fileName: "a.mkv" }),
  makeOutput({ path: "D:\\b.txt", fileName: "b.txt" }),
]), ["D:\\a.mkv"]);

eq(
  "错误码提取",
  chapterErrorCode("[CHAPTER_PLAYER_NOT_RUNNING] 播放器未运行"),
  "CHAPTER_PLAYER_NOT_RUNNING",
);
eq("错误码非错误串", chapterErrorCode("随便一条消息"), null);
check("播放器未运行判定", isChapterPlayerNotRunning("[CHAPTER_PLAYER_NOT_RUNNING] mpv 未运行"));
check("非播放器错误判定", !isChapterPlayerNotRunning("[OCR_TIMEOUT] 超时"));
includes(
  "播放器未运行提示",
  describeChapterOcrError("[CHAPTER_PLAYER_NOT_RUNNING] mpv not running"),
  "播放光盘菜单",
);
includes("OCR 语言包提示", describeChapterOcrError("[OCR_LANGUAGE_UNAVAILABLE] missing"), "语言包");
includes("MPLS 播放列表提示", describeChapterOcrError("[MPLS_PLAYLIST_NOT_FOUND] missing"), "PLAYLIST");
includes("mkvpropedit 提示", describeChapterOcrError("[MKVPROPEDIT_NOT_FOUND] missing"), "MKVToolNix");
eq("未知错误码无提示", describeChapterOcrError("[SOMETHING_NEW] x"), null);
eq("无错误码无提示", describeChapterOcrError("纯文本"), null);

/* ─── OCR 引擎选择 + Paddle 只读状态文案 + 大小格式化 ─────────────────── */

const PADDLE_FILE_NAMES = [
  "PP-OCRv6_small_det/inference.onnx",
  "PP-OCRv6_small_det/inference.yml",
  "PP-OCRv6_small_rec/inference.onnx",
  "PP-OCRv6_small_rec/inference.yml",
] as const;

const PADDLE_FILE_BYTES = [9_880_512, 885, 21_159_378, 150_579] as const;

/** 构造 `chapter_ocr_engine_status` 夹具（默认 = 4 个文件全部缺失）。 */
function makePaddleStatus(overrides: Partial<PaddleOcrStatusDto> = {}): PaddleOcrStatusDto {
  const missingFiles = overrides.missingFiles ?? [...PADDLE_FILE_NAMES];
  const invalidFiles = overrides.invalidFiles ?? [];
  const available = overrides.available ?? false;
  const installedBytes =
    overrides.installedBytes ??
    (available ? 31_191_354 : 0);
  return {
    engine: "paddle",
    available,
    version: "PP-OCRv6_small",
    modelDir: "C:\\Users\\ExampleUser\\AppData\\Local\\Blushift\\deps\\paddleocr",
    installDir: "C:\\Users\\ExampleUser\\AppData\\Local\\Blushift\\deps\\paddleocr",
    source: "user",
    missingFiles,
    invalidFiles,
    expectedDownloadBytes: 31_191_354,
    installedBytes,
    files: PADDLE_FILE_NAMES.map((name, index) => ({
      name,
      url: `https://huggingface.co/PaddlePaddle/PP-OCRv6_small/resolve/main/${name}`,
      expectedBytes: PADDLE_FILE_BYTES[index],
      present: available || (!missingFiles.includes(name) && !invalidFiles.includes(name)),
      valid: available,
    })),
    detail:
      overrides.detail ??
      (available
        ? "Paddle OCR 模型已就绪（来源：user）"
        : "未安装 Paddle OCR 模型（可选增强，不随包分发）"),
    ...overrides,
  };
}

const statusReady = makePaddleStatus({ available: true, missingFiles: [], invalidFiles: [] });
const statusMissing = makePaddleStatus();
const noRuntime = makePaddleStatus({ compiledIn: false, windowsOcrSupported: false });
eq("未编入引擎不可安装", summarizePaddleOcrStatus(noRuntime).canInstall, false);
includes("非 Windows 不宣称回退", planChapterOcrEngine("auto", noRuntime).warning ?? "", "不含 PaddleOCR");
includes("非 Windows 不用 Windows 引擎", planChapterOcrEngine("windows", noRuntime).warning ?? "", "不支持");
const statusPartial = makePaddleStatus({
  missingFiles: [PADDLE_FILE_NAMES[2]],
  invalidFiles: [PADDLE_FILE_NAMES[3]],
  installedBytes: 29_000_000,
});
const statusInvalid = makePaddleStatus({
  missingFiles: [],
  invalidFiles: [PADDLE_FILE_NAMES[1]],
  installedBytes: 30_000_000,
});
const statusOverride = makePaddleStatus({
  source: "override",
  missingFiles: [PADDLE_FILE_NAMES[0]],
  installedBytes: 9_000_000,
});

eq("默认引擎 auto", DEFAULT_CHAPTER_OCR_ENGINE, "auto");
eq(
  "引擎选项顺序",
  CHAPTER_OCR_ENGINES.map((item) => item.value),
  ["auto", "windows", "paddle"],
);
check("auto 合法", isChapterOcrEngine("auto"));
check("windows 合法", isChapterOcrEngine("windows"));
check("paddle 合法", isChapterOcrEngine("paddle"));
check("非法引擎拒绝", !isChapterOcrEngine("tesseract"));
eq("引擎标签 auto", chapterOcrEngineLabel("auto"), "自动（推荐）");
eq("引擎标签未知原样", chapterOcrEngineLabel("tesseract"), "tesseract");
includes("引擎说明 auto", chapterOcrEngineHint("auto"), "Paddle");
eq("未知引擎无说明", chapterOcrEngineHint("tesseract"), null);

eq("来源 override", paddleOcrSourceLabel("override"), "环境变量 BLUSHIFT_PADDLEOCR_MODELS 覆盖");
includes("来源 user", paddleOcrSourceLabel("user"), "paddleocr");
includes("来源 portable", paddleOcrSourceLabel("portable"), "data\\deps");
eq("未知来源原样", paddleOcrSourceLabel(""), "未知来源");

eq("大小 MiB（与后端 29.7 MiB 一致）", formatPaddleBytes(31_191_354), "29.7 MiB");
eq("大小 512B", formatPaddleBytes(512), "512 B");
eq("大小 1 MiB", formatPaddleBytes(1_048_576), "1.0 MiB");
eq("大小负数未知", formatPaddleBytes(-1), "未知");
eq("大小 NaN 未知", formatPaddleBytes(Number.NaN), "未知");
eq("大小描述含原始字节", describePaddleBytes(31_191_354), "29.7 MiB（31,191,354 字节）");
eq("下载约 31 MB", paddleDownloadApproxMegabytes(31_191_354), 31);
eq("下载大小 0 退化", paddleDownloadApproxMegabytes(0), 0);
eq(
  "下载按钮文案",
  paddleDownloadButtonLabel(31_191_354),
  "下载增强 OCR（约 31 MB）",
);
eq("下载按钮无大小时退化", paddleDownloadButtonLabel(0), "下载增强 OCR");

const summaryUnknown = summarizePaddleOcrStatus(null);
eq("未查询状态", summaryUnknown.availability, "unknown");
eq("未查询徽标", summaryUnknown.statusLabel, "未查询");
check("未查询不可安装", !summaryUnknown.canInstall);

const summaryReady = summarizePaddleOcrStatus(statusReady);
eq("已就绪状态", summaryReady.availability, "ready");
eq("已就绪徽标", summaryReady.statusLabel, "已就绪");
check("已就绪 auto 优先", summaryReady.usedByAuto);
check("已就绪无需安装", !summaryReady.canInstall);
includes("已就绪说明", summaryReady.statusDetail, "优先使用增强 OCR");

const summaryMissing = summarizePaddleOcrStatus(statusMissing);
eq("未安装状态", summaryMissing.availability, "missing");
eq("未安装徽标", summaryMissing.statusLabel, "未安装");
eq("未安装问题文件数", summaryMissing.problemFileCount, 4);
check("未安装可安装", summaryMissing.canInstall);
includes("未安装说明按钮", summaryMissing.statusDetail, "下载增强 OCR（约 31 MB）");
includes("未安装说明不自动", summaryMissing.statusDetail, "不会自动安装");

const summaryPartial = summarizePaddleOcrStatus(statusPartial);
eq("缺文件状态", summaryPartial.availability, "partial");
eq("缺文件徽标", summaryPartial.statusLabel, "缺文件");

const summaryInvalid = summarizePaddleOcrStatus(statusInvalid);
eq("损坏状态", summaryInvalid.availability, "invalid");
eq("损坏徽标", summaryInvalid.statusLabel, "文件损坏");
includes("损坏说明", summaryInvalid.statusDetail, "校验失败");

const summaryOverride = summarizePaddleOcrStatus(statusOverride);
eq("覆盖配置状态", summaryOverride.availability, "override-invalid");
eq("覆盖配置徽标", summaryOverride.statusLabel, "覆盖配置无效");
check("覆盖配置禁用安装", !summaryOverride.canInstall);
includes("覆盖配置说明", summaryOverride.statusDetail, "BLUSHIFT_PADDLEOCR_MODELS");

const summaryOdd = summarizePaddleOcrStatus(
  makePaddleStatus({ missingFiles: [], invalidFiles: [] }),
);
includes("异常状态提示刷新", summaryOdd.statusDetail, "刷新状态");

eq("windows 计划", planChapterOcrEngine("windows", statusMissing).warning, null);
includes(
  "windows 计划说明",
  planChapterOcrEngine("windows", statusMissing).detail,
  "Windows 内置 OCR",
);
includes(
  "paddle 未就绪警告",
  planChapterOcrEngine("paddle", statusMissing).warning ?? "",
  "模型未安装或不完整",
);
includes("指定 paddle 不自动换引擎", planChapterOcrEngine("paddle", statusMissing).detail, "不会自动换引擎");
eq("paddle 就绪无警告", planChapterOcrEngine("paddle", statusReady).warning, null);
includes(
  "paddle 就绪说明",
  planChapterOcrEngine("paddle", statusReady).detail,
  "PaddleOCR PP-OCRv6",
);
includes(
  "auto 未查询说明",
  planChapterOcrEngine("auto", null).detail,
  "本地模型状态",
);
includes(
  "auto 就绪优先",
  planChapterOcrEngine("auto", statusReady).detail,
  "优先使用 PaddleOCR",
);
includes(
  "auto 未安装走 Windows",
  planChapterOcrEngine("auto", statusMissing).detail,
  "使用 Windows OCR",
);
includes(
  "auto 覆盖无效警告",
  planChapterOcrEngine("auto", statusOverride).warning ?? "",
  "BLUSHIFT_PADDLEOCR_MODELS",
);

const langWindows = describeChapterOcrLanguageUsage("windows", statusMissing);
check("windows 语言生效", langWindows.appliesNow);
includes("windows 语言说明", langWindows.note, "语言包");
const langPaddle = describeChapterOcrLanguageUsage("paddle", statusReady);
check("paddle 语言不生效", !langPaddle.appliesNow);
includes("paddle 多语种说明", langPaddle.note, "语种");
check("auto 就绪语言不生效", !describeChapterOcrLanguageUsage("auto", statusReady).appliesNow);
check("auto 未安装语言生效", describeChapterOcrLanguageUsage("auto", statusMissing).appliesNow);
check("auto 未查询语言不生效", !describeChapterOcrLanguageUsage("auto", null).appliesNow);

eq("结果引擎标签 paddle", chapterOcrResultEngineLabel("paddle"), "PaddleOCR 增强（PP-OCRv6）");
eq("结果引擎标签 windows", chapterOcrResultEngineLabel("windows"), "Windows OCR（内置）");
eq("结果引擎标签未知原样", chapterOcrResultEngineLabel("tesseract"), "tesseract");
includes("结果引擎说明", chapterOcrEngineResultDetail(ocr), "实际引擎：Windows OCR（内置）");
eq(
  "结果引擎说明无 detail",
  chapterOcrEngineResultDetail({ engine: "paddle", engineDetail: "" }),
  "实际引擎：PaddleOCR 增强（PP-OCRv6）",
);

{
  const warnings = ["Paddle OCR 已回退 Windows OCR", "日本語の診断", "Another warning"];
  const result = { engine: "windows", warnings };
  eq("旧响应不根据文字推断引擎", chapterWarnings(result), { fallback: null, warnings });
  const fallback = { from: "paddle" as const, code: "OCR_PADDLE_ENGINE_FAILED", warningIndex: 1 };
  eq("回退标注不依赖文本、语言或首条位置", chapterWarnings({ ...result, fallback }), {
    fallback: { code: fallback.code, detail: warnings[1] },
    warnings: [warnings[0], warnings[2]],
  });
  for (const warningIndex of [-1, 0.5, 3, NaN]) {
    eq("无效警告位置不丢信息", chapterWarnings({ ...result, fallback: { ...fallback, warningIndex } }),
      { fallback: null, warnings });
  }
  eq("引擎与回退信息冲突时保留原始警告", chapterWarnings({ ...result, engine: "paddle", fallback }),
    { fallback: null, warnings });
}
eq(
  "安装结果摘要",
  describePaddleInstallResult({
    version: "PP-OCRv6_small",
    modelDir: "D:\\models\\paddleocr",
    bytes: 31_191_354,
    elapsedMs: 75_000,
  }),
  "PaddleOCR PP-OCRv6_small 模型安装完成：29.7 MiB → D:\\models\\paddleocr（耗时 75 秒）。",
);

includes(
  "paddle 缺失错误提示",
  describeChapterOcrError("[OCR_PADDLE_MODELS_MISSING] x"),
  "下载增强 OCR",
);
includes(
  "paddle 取消提示",
  describeChapterOcrError("[OCR_PADDLE_INSTALL_CANCELLED] x"),
  "取消",
);
includes(
  "paddle 安装中提示",
  describeChapterOcrError("[OCR_PADDLE_INSTALL_RUNNING] x"),
  "取消安装",
);
includes(
  "paddle 下载失败提示",
  describeChapterOcrError("[OCR_PADDLE_DOWNLOAD_FAILED] x"),
  "网络",
);
includes(
  "引擎不支持提示",
  describeChapterOcrError("[OCR_ENGINE_UNSUPPORTED] x"),
  "引擎",
);

/* ══════════════════════════════════════════════════════════════════════════
 * 多集动画同名盘名 / 建议优先级 / 多页合并 / 软排除 / 片尾标记 / 批量粘贴 / 校验
 * ══════════════════════════════════════════════════════════════════════════ */

/* ─── 1. 动画 BD：多集共享盘名 → 文件名匹配必须返回 null（不再误配 Title #0）── */

const FRIEREN_T0 = makeTitle({
  id: 61,
  name: "FRIEREN_VOL1",
  chapters: 4,
  sourceMpls: 861,
  sourceMplsRaw: "00861.mpls",
  outputName: null,
});
const FRIEREN_T1 = makeTitle({
  id: 62,
  name: "FRIEREN_VOL1",
  chapters: 4,
  sourceMpls: 862,
  sourceMplsRaw: "00862.mpls",
  outputName: null,
});
const FRIEREN_T2 = makeTitle({
  id: 63,
  name: "FRIEREN_VOL1",
  chapters: 4,
  sourceMpls: 863,
  sourceMplsRaw: "00863.mpls",
  outputName: null,
});
const FRIEREN_DISC = [FRIEREN_T0, FRIEREN_T1, FRIEREN_T2];

eq(
  "同名盘名多集：Ep1 文件名 → null（多候选歧义）",
  matchTitleForMkvFileName(FRIEREN_DISC, "D:\\Rips\\FRIEREN_VOL1_t01.mkv"),
  null,
);
eq(
  "同名盘名多集：Ep2 文件名 → null（不再全部误配 Title #0）",
  matchTitleForMkvFileName(FRIEREN_DISC, "D:\\Rips\\FRIEREN_VOL1_t02.mkv"),
  null,
);
eq(
  "同名盘名多集：outputName 精确唯一时仍可命中",
  matchTitleForMkvFileName(
    [{ ...FRIEREN_T0, outputName: "FRIEREN_VOL1_t00.mkv" }, FRIEREN_T1, FRIEREN_T2],
    "D:\\Rips\\FRIEREN_VOL1_t00.mkv",
  )?.id,
  61,
);
eq(
  "同名 outputName 多候选 → null（无法区分）",
  matchTitleForMkvFileName(
    [
      { ...FRIEREN_T0, outputName: "FRIEREN_VOL1_t00.mkv" },
      { ...FRIEREN_T1, outputName: "FRIEREN_VOL1_t00.mkv" },
    ],
    "D:\\Rips\\FRIEREN_VOL1_t00.mkv",
  ),
  null,
);
eq(
  "建议：同名盘名多集 → 不按文件名硬配，改走唯一勾选",
  suggestChapterOcrTarget({
    titles: FRIEREN_DISC,
    selected: new Set([FRIEREN_T1.id]),
    mkvPath: "D:\\Rips\\FRIEREN_VOL1_t01.mkv",
  }).title?.id,
  62,
);

/* ─── 2. 建议优先级：文件名精确匹配必须先于 selected.size === 1 ────────────── */

const exactBeatsSelected = suggestChapterOcrTarget({
  titles: [MOVIE, CONCERT, EP1, EP2],
  selected: new Set([CONCERT.id]),
  mkvPath: "D:\\Rips\\The_Matrix_t00.mkv",
});
eq("建议：文件名精确匹配优先于单选", exactBeatsSelected.title?.id, 2);
eq("建议：精确匹配 reason", exactBeatsSelected.reason, "matched_mkv");
eq("建议：精确匹配 confidence", exactBeatsSelected.confidence, "exact");
eq("建议：精确匹配无需核对", exactBeatsSelected.needsConfirm, false);

const onlyCandidateSuggestion = suggestChapterOcrTarget({
  titles: [EP2],
  selected: new Set([EP2.id]),
  mkvPath: "D:\\Rips\\x.mkv",
});
eq("建议：唯一候选 reason", onlyCandidateSuggestion.reason, "only_candidate");
eq("建议：唯一候选需要确认", onlyCandidateSuggestion.needsConfirm, true);

const singleSelectedSuggestion = suggestChapterOcrTarget({
  titles: [MOVIE, CONCERT],
  selected: new Set([CONCERT.id]),
  mkvPath: "D:\\Rips\\anything.mkv",
});
eq("建议：单选 reason", singleSelectedSuggestion.reason, "single_selected");
eq("建议：单选 confidence", singleSelectedSuggestion.confidence, "selected");
eq("建议：勾选标题需要确认", singleSelectedSuggestion.needsConfirm, true);

const longestNeedsConfirm = suggestChapterOcrTarget({
  titles: [EP1, EP2],
  selected: new Set([EP1.id, EP2.id]),
  mkvPath: "D:\\Rips\\unknown.mkv",
});
eq("建议：最长兜底 reason", longestNeedsConfirm.reason, "longest");
eq("建议：最长兜底 confidence", longestNeedsConfirm.confidence, "guess");
eq("建议：最长兜底 needsConfirm=true", longestNeedsConfirm.needsConfirm, true);
eq(
  "建议：最长兜底核对文案",
  CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT,
  "请核对 MKV 对应的标题和播放列表。",
);
eq(
  "建议：无候选 reason/confidence/needsConfirm",
  [
    noCandidateSuggestion.reason,
    noCandidateSuggestion.confidence,
    noCandidateSuggestion.needsConfirm,
  ],
  [null, null, false],
);

/* ─── 3. 手动修改按 startNs 保留（行号变化/软排除/恢复都不丢）──────────────── */

const startRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(3),
  candidates: makeCandidates(["One", "Two", "Three"]),
});
const editedExcludedRows: ChapterOcrRow[] = startRows.map((row) =>
  row.index === 1
    ? { ...row, name: "手动名", edited: true, exclusion: "manual" as const }
    : row,
);
/* 故意打乱 index：跨次对齐只能依赖 startNs，不能依赖可变行号。 */
const shiftedPreviousRows = editedExcludedRows.map((row, position) => ({
  ...row,
  index: position === 1 ? 0 : position,
}));
const reOcrRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(3),
  candidates: makeCandidates(["A", "B", "C"]),
  previous: shiftedPreviousRows,
});
eq("软排除：按 startNs 保留手动名", reOcrRows[1].name, "手动名");
eq("软排除：保留手动排除", reOcrRows[1].exclusion, "manual");
eq("软排除：行数不变（永不删除）", reOcrRows.length, 3);
eq("软排除：时间仍来自 MPLS", reOcrRows[1].startNs, makeChapters(3)[1].startNs);

const restoredExcludedRows = reOcrRows.map((row) =>
  row.index === 1 ? { ...row, exclusion: null } : row,
);
const reOcrAfterRestore = mergeChapterRowsWithOcr({
  chapters: makeChapters(3),
  candidates: makeCandidates(["D", "E", "F"]),
  previous: restoredExcludedRows,
});
eq("恢复行：手动名仍保留", reOcrAfterRestore[1].name, "手动名");
eq("恢复行：清空排除状态", reOcrAfterRestore[1].exclusion, null);

/* ─── 4. 多页菜单：第 1 页 1–6，第 2 页 1–6 兜底 + 7–12 真实名 → 12 个全真名 ── */

const twelveChapters = makeChapters(12);
const pageOneRows = mergeChapterRowsWithOcr({
  chapters: twelveChapters.slice(0, 6),
  candidates: makeCandidates([
    "Page1 A",
    "Page1 B",
    "Page1 C",
    "Page1 D",
    "Page1 E",
    "Page1 F",
  ]),
});
const pageTwoCandidates = makeCandidates([
  "Chapter 1",
  "Chapter 2",
  "Chapter 3",
  "Chapter 4",
  "Chapter 5",
  "Chapter 6",
  "Page2 G",
  "Page2 H",
  "Page2 I",
  "Page2 J",
  "Page2 K",
  "Page2 L",
]);
const mergedPagesRows = mergeChapterRowsWithOcr({
  chapters: twelveChapters,
  candidates: pageTwoCandidates,
  previous: pageOneRows,
  totalDurationNs: 12 * 300_000_000_000,
});
eq("多页合并：行数 12", mergedPagesRows.length, 12);
eq(
  "多页合并：前 6 章保留第 1 页真实名",
  mergedPagesRows.slice(0, 6).map((row) => row.name),
  ["Page1 A", "Page1 B", "Page1 C", "Page1 D", "Page1 E", "Page1 F"],
);
eq(
  "多页合并：后 6 章来自第 2 页",
  mergedPagesRows.slice(6).map((row) => row.name),
  ["Page2 G", "Page2 H", "Page2 I", "Page2 J", "Page2 K", "Page2 L"],
);
check(
  "多页合并：前 6 章不被标为待核对",
  mergedPagesRows.slice(0, 6).every((row) => !row.padded && !row.edited),
);
check(
  "多页合并：全部 12 章都有真实名称",
  mergedPagesRows.every((row) => !row.name.startsWith("Chapter ")),
);

/* ─── 5. 片尾结束标记：35 章演唱会末章 0.5s + 兜底名 → 自动软排除（可恢复）──── */

const concertChapters = makeChapters(35);
const concertCandidates = makeCandidates([
  ...Array.from({ length: 34 }, (_, index) => `曲目 ${index + 1}`),
  "Chapter 35",
]);
const concertTotalNs = 34 * 300_000_000_000 + 500_000_000; // 末章距片尾 0.5 秒
const concertRows = mergeChapterRowsWithOcr({
  chapters: concertChapters,
  candidates: concertCandidates,
  totalDurationNs: concertTotalNs,
});
eq("片尾标记：行数仍为 35（不删行）", concertRows.length, 35);
eq("片尾标记：末章自动排除", concertRows[34].exclusion, "endMarker");
eq("片尾标记：阈值常量 2 秒", TRAILING_END_MARK_THRESHOLD_NS, 2_000_000_000);
eq("片尾标记：生效章节 34", validateChapterRows(concertRows).activeCount, 34);
eq("片尾标记：写入 payload 34 章", buildChapterApplyPayload(concertRows).length, 34);
eq("片尾标记：第 34 章仍生效", concertRows[33].exclusion, null);

const restoredConcertRows = concertRows.map((row) =>
  row.index === 34 ? { ...row, exclusion: null } : row,
);
eq("片尾标记：用户恢复后生效 35", validateChapterRows(restoredConcertRows).activeCount, 35);
eq("片尾标记：用户恢复后 payload 35", buildChapterApplyPayload(restoredConcertRows).length, 35);

const reMergedConcertRows = mergeChapterRowsWithOcr({
  chapters: concertChapters,
  candidates: concertCandidates,
  previous: concertRows,
  totalDurationNs: concertTotalNs,
});
eq("片尾标记：重新识别后仍保持自动排除", reMergedConcertRows[34].exclusion, "endMarker");

const realLastPageCandidates = makeCandidates([
  ...Array.from({ length: 34 }, (_, index) => `曲目 ${index + 1}`),
  "Encore",
]);
const realLastMergedRows = mergeChapterRowsWithOcr({
  chapters: concertChapters,
  candidates: realLastPageCandidates,
  previous: concertRows,
  totalDurationNs: concertTotalNs,
});
eq("片尾标记：出现真实名称时自动恢复", realLastMergedRows[34].exclusion, null);
eq("片尾标记：自动恢复后名称为真实名", realLastMergedRows[34].name, "Encore");

const farFromEndRows = mergeChapterRowsWithOcr({
  chapters: concertChapters,
  candidates: concertCandidates,
  totalDurationNs: 34 * 300_000_000_000 + 3_000_000_000, // 距片尾 3 秒 > 阈值
});
eq("片尾标记：距片尾 3 秒不排除", farFromEndRows[34].exclusion, null);

const positionalMergeRows = mergeChapterRowsWithOcr(
  makeChapters(2),
  makeCandidates(["One", "Chapter 2"]),
  undefined,
  300_500_000_000,
);
eq("位置参数式 merge：totalDurationNs 生效", positionalMergeRows[1].exclusion, "endMarker");
eq("位置参数式 merge：行数", positionalMergeRows.length, 2);

/* ─── 6. 批量粘贴：剥离章号、跳过排除行、时间完全不动 ─────────────────────── */

const pasteBaseRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(7),
  candidates: makeCandidates([
    "Track 1",
    "Track 2",
    "Track 3",
    "Track 4",
    "Track 5",
    "Track 6",
    "Track 7",
  ]),
});
const pasteRows: ChapterOcrRow[] = pasteBaseRows.map((row) =>
  row.index === 3 ? { ...row, exclusion: "manual" as const } : row,
);
const pasteStartNs = pasteRows.map((row) => row.startNs);
const pasteResult = applyBatchPasteNames(
  pasteRows,
  [
    "01. Opening",
    "2、The Journey",
    "03 - Finale",
    "本行已排除",
    "1984",
    "2001: A Space Odyssey",
    "",
    "第1章 序章",
    "Track 05 - Encore",
  ].join("\n"),
);
eq("批量粘贴：填入 6 个生效行", pasteResult.appliedCount, 6);
eq("批量粘贴：完整列表按 MPLS 章节位置对应", pasteResult.fullList, true);
eq("批量粘贴：跳过 1 个空行", pasteResult.skippedEmptyLines, 1);
eq("批量粘贴：行数不变", pasteResult.rows.length, 7);
eq("批量粘贴：01. 前缀剥离", pasteResult.rows[0].name, "Opening");
eq("批量粘贴：2、前缀剥离", pasteResult.rows[1].name, "The Journey");
eq("批量粘贴：03 - 前缀剥离", pasteResult.rows[2].name, "Finale");
eq("批量粘贴：排除行不被填入", pasteResult.rows[3].name, "Track 4");
eq("批量粘贴：排除行仍排除", pasteResult.rows[3].exclusion, "manual");
eq("批量粘贴：1984 不被当章号", pasteResult.rows[4].name, "1984");
eq("批量粘贴：2001: A Space Odyssey 保留", pasteResult.rows[5].name, "2001: A Space Odyssey");
eq("批量粘贴：第1章 前缀剥离", pasteResult.rows[6].name, "序章");
eq(
  "批量粘贴：startNs 完全未改动",
  pasteResult.rows.map((row) => row.startNs),
  pasteStartNs,
);
check(
  "批量粘贴：填入行标记为手动编辑",
  [0, 1, 2, 4, 5, 6].every((index) => pasteResult.rows[index].edited),
);
check(
  "批量粘贴：填入行清除待核对",
  [0, 1, 2, 4, 5, 6].every((index) => !pasteResult.rows[index].padded),
);
const activeOnly = applyBatchPasteNames(pasteRows, "A\nB\nC\nD\nE\nF");
eq("批量粘贴：仅生效行模式", activeOnly.fullList, false);
eq("批量粘贴：生效行顺次对应", activeOnly.rows.map((row) => row.name), ["A", "B", "C", "Track 4", "D", "E", "F"]);

const trackStripRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(1),
  candidates: makeCandidates(["placeholder"]),
});
const trackStripResult = applyBatchPasteNames(trackStripRows, "Track 07 - Encore");
eq("批量粘贴：Track 前缀剥离", trackStripResult.rows[0].name, "Encore");
eq("批量粘贴：Track 前缀填入计数", trackStripResult.appliedCount, 1);

const separatorRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(4),
  candidates: makeCandidates(["A", "B", "C", "D"]),
});
const separatorResult = applyBatchPasteNames(
  separatorRows,
  ["1) Prologue", "05: Fifth", "501. Not stripped", "500 上限"].join("\n"),
);
eq(
  "批量粘贴：) / : / 空格 分隔符与 1..=500 边界",
  separatorResult.rows.map((row) => row.name),
  ["Prologue", "Fifth", "501. Not stripped", "上限"],
);

/* ─── 7. 写入 payload 跳过排除行；校验空名且绝不静默改写 ───────────────────── */

const validationBaseRows = mergeChapterRowsWithOcr({
  chapters: makeChapters(7),
  candidates: makeCandidates([
    "Opening",
    "Opening",
    "Placeholder 3",
    "Chapter 4",
    "Long",
    "Control",
    "Excluded",
  ]),
});
const validationRows: ChapterOcrRow[] = validationBaseRows.map((row) => {
  if (row.index === 2) return { ...row, name: "", padded: true };
  if (row.index === 4) return { ...row, name: "x".repeat(121) };
  if (row.index === 5) return { ...row, name: "bad\u0001name" };
  if (row.index === 6) {
    return { ...row, exclusion: "manual" as const };
  }
  return row;
});
const validation = validateChapterRows(validationRows);
eq("校验：生效行数", validation.activeCount, 6);
eq("校验：排除行数", validation.excludedCount, 1);
eq("校验：空名称 index", validation.emptyIndices, [2]);
eq("校验：占位符计数", validation.placeholderCount, 1);
eq("校验：重复名称数", validation.duplicateNamesCount, 1);
eq("校验：超长名称 index", validation.tooLongIndices, [4]);
eq("校验：控制字符 index", validation.controlCharIndices, [5]);
eq("校验：空名保持为空（不静默改写）", validationRows[2].name, "");
eq("写入：跳过排除行", buildChapterApplyPayload(validationRows).length, 6);
eq("写入：空名仍为空（由 UI 阻止提交）", buildChapterApplyPayload(validationRows)[2].name, "");
check(
  "写入：排除行名称不进入 payload",
  !buildChapterApplyPayload(validationRows).some((chapter) => chapter.name === "Excluded"),
);

const filledRows = fillEmptyAndPlaceholderDefaults(validationRows);
eq("一键填充：空名填 Chapter N", filledRows[2].name, "Chapter 3");
eq("一键填充：标记手动编辑", filledRows[2].edited, true);
eq("一键填充：空项清空", validateChapterRows(filledRows).emptyIndices, []);
eq("一键填充：排除行保持原样", filledRows[6].name, "Excluded");
eq("一键填充：排除行仍排除", filledRows[6].exclusion, "manual");

/* ─── 8. 仅读时间 / 手动模式 + DTO 便捷入口传递总时长 ─────────────────────── */

const manualChapters = makeChapters(3);
const manualScan: ChapterScanDto = {
  ...scan,
  chapters: manualChapters,
  totalDurationNs: 600_500_000_000, // 末章距片尾 0.5 秒 → 自动排除
};
const manualRows = buildManualChapterRows(manualScan);
eq("手动模式：行数跟随 MPLS", manualRows.length, 3);
eq(
  "手动模式：Chapter N 占位名",
  manualRows.map((row) => row.name),
  ["Chapter 1", "Chapter 2", "Chapter 3"],
);
check("手动模式：占位行标记待核对", manualRows.every((row) => row.padded));
eq(
  "手动模式：时间来自 MPLS",
  manualRows.map((row) => row.startNs),
  manualChapters.map((chapter) => chapter.startNs),
);
eq("手动模式：片尾标记自动排除", manualRows[2].exclusion, "endMarker");

const manualPreviousRows = manualRows.map((row) =>
  row.index === 0 ? { ...row, name: "序曲", edited: true } : row,
);
const manualRowsWithEdit = buildManualChapterRows(manualScan, manualPreviousRows);
eq("手动模式：按 startNs 保留手动编辑", manualRowsWithEdit[0].name, "序曲");
eq("手动模式：保留编辑后不再待核对", manualRowsWithEdit[0].padded, false);
eq("手动模式：未编辑行仍为占位名", manualRowsWithEdit[1].name, "Chapter 2");
const clearedEdit = { ...manualRows[0], name: "", edited: true };
const partialOcr = mergeChapterRowsWithOcr({
  chapters: manualScan.chapters,
  candidates: makeCandidates(["", "Middle", "Chapter 3"]),
  totalDurationNs: manualScan.totalDurationNs,
});
eq("空 OCR 候选用占位名并标记待核对", [partialOcr[0].name, partialOcr[0].padded], ["Chapter 1", true]);
eq("手动重读保留已识别名称与用户刻意清空的名称",
  buildManualChapterRows(manualScan, [clearedEdit, ...partialOcr.slice(1)]).map((row) => row.name),
  ["", "Middle", "Chapter 3"],
);

const trailingScan: ChapterScanDto = {
  ...scan,
  chapters: makeChapters(3),
  totalDurationNs: 600_500_000_000,
};
const trailingDtoRows = buildChapterOcrRows(trailingScan, {
  ...ocr,
  candidates: makeCandidates(["Opening", "Middle", "Chapter 3"]),
});
eq("DTO 便捷入口：传递 totalDurationNs 并排除片尾标记", trailingDtoRows[2].exclusion, "endMarker");
eq("DTO 便捷入口：前两章不排除", trailingDtoRows[0].exclusion, null);
eq(
  "DTO 便捷入口：旧函数名兼容",
  buildChapterRowsFromScanAndOcr(trailingScan, {
    ...ocr,
    candidates: makeCandidates(["Opening", "Middle", "Chapter 3"]),
  }).length,
  3,
);

// 显示序号与 MPLS 槽位相互独立，校对草稿只借给相同时间轴的拆分计划。
{
  const original = mergeChapterRowsWithOcr(chapters, makeCandidates(["Opening", "MC", "Encore"]));
  const shifted = moveChapterName(original, 2, 0);
  eq("拖动为插入，保持中间项顺序", shifted.map((row) => row.name), ["Encore", "Opening", "MC"]);
  eq("原草稿不可变", original.map((row) => row.name), ["Opening", "MC", "Encore"]);
  eq("拖动不改时间", shifted.map((row) => row.startNs), chapters.map((row) => row.startNs));
  eq("候选不跟着移动", shifted.map(resetChapterRowToCandidate).map((row) => row.name), ["Opening", "MC", "Encore"]);
  eq("重新识别不覆盖排序", mergeChapterRowsWithOcr(chapters, firstCandidates, shifted).map((row) => row.name),
    ["Encore", "Opening", "MC"]);
  for (const [from, to] of [[0, 0], [-1, 0], [0, 3], [1.5, 2], [NaN, 1]]) {
    check("无效移位保持原对象", moveChapterName(original, from, to) === original);
  }
  const skipped = original.map((row) => ({ ...row, exclusion: row.index === 1 ? "manual" as const : null }));
  const moved = moveChapterName(skipped, 0, 1);
  check("排除行不可被移动", moved[1] === skipped[1]);
  eq("写入原时间点和新顺序", buildChapterApplyPayload(moved), [
    { name: "Encore", startNs: chapters[0].startNs }, { name: "Opening", startNs: chapters[2].startNs },
  ]);
  eq("排除后默认名自动编号", renumberDefaultNames(buildManualChapterRows(scan).map((row) => ({
    ...row, exclusion: row.index === 1 ? "manual" as const : null,
  })))[2].name, "Chapter 2");
  const corrected = moveChapterName(firstRows, 2, 0);
  eq("空位插入后自动编号", corrected[0].name, "Chapter 1");
  eq("手动留出的漏识别位置复识别后仍在",
    mergeChapterRowsWithOcr(chapters, firstCandidates, corrected)[0].name, "Chapter 1");

  const draft = { mkvPath: "concert.mkv", scan, rows: moved };
  const lookup = (dto = scan) => chapterNamesForSplit(draft, "concert.mkv", dto);
  eq("按时间导入，跳过排除章节", [...lookup()], [[chapters[0].startNs, "Encore"], [chapters[2].startNs, "Opening"]]);
  eq("不导入默认名称", chapterNamesForSplit({ ...draft, rows: firstRows }, draft.mkvPath, scan).size, 2);
  eq("不同文件不串用", chapterNamesForSplit(draft, "episode.mkv", scan).size, 0);
  check("数值形式的 MPLS 正确补零", isChapterScanFor(scan, "G", 800));
  check("来源不一致拒绝", !isChapterScanFor(scan, "E", 800));
  check("播放列表不同拒绝", !isChapterScanFor(scan, "G", "00900"));
  for (const change of [
    { source: "H" }, { playlistPath: "/other" }, { playlistId: "00200" },
    { totalDurationNs: scan.totalDurationNs + 1 }, { chapters: chapters.slice(0, 2) },
    { chapters: chapters.map((item) => ({ ...item, startNs: item.startNs + 1 })) },
  ]) {
    const changed = { ...scan, ...change };
    check("时间轴变化拒绝套用校对稿", !sameChapterTimeline(scan, changed) && !lookup(changed).size);
  }
  const looksLike = (...texts: string[]) => looksLikeEpisodeMenu(texts.map((text) => ({ text })));
  check("中日英选集标题", looksLike("选 集") && looksLike("各 話 選 択") && looksLike("Episode Selection"));
  check("中日英集号", looksLike("第１集", "第２集") && looksLike("第 5 話 海", "第６話 列車") && looksLike("EP. 05", "Episode 6"));
  check("动画单集章节不是选集菜单", !looksLike("第5話", "01 OP", "02 Aパート", "03 Bパート", "04 ED"));
  check("同集多处出现不干预", !looksLike("Episode 01", "EP. 1", "Chapter Select"));
  check("演唱会曲号不是集号", !looksLike("01 - Opening", "02 - Encore", "Track 03", "Chapter Select"));
  eq("选择日文行去除 OCR 多余空格", menuLineName("第 5 話 海 か ら の 手 紙"), "第5話海からの手紙");
  eq("英文行保留单词间距", menuLineName("  The Last Train  "), "The Last Train");
  eq("Linux 不误报 Windows 语言选项", describeChapterOcrLanguageUsage("auto",
    makePaddleStatus({ windowsOcrSupported: false, available: false })).appliesNow, false);
}

// 同样的章点可能来自原盘、历史或另一份 MKV。文件、来源和原始顺序都必须匹配。
{
  const path = "C:\\Rips\\演唱会.MKV";
  const embedded: ChapterScanDto = {
    ...scan, source: path, playlistPath: path, playlistId: null, timestampSource: "mkv",
    playitemCount: 0, embeddedNames: ["  序章  ", "", "Chapter 03"],
  };
  for (const valid of [path, "D:/rips/Show.mkv", "/media/shows/main.mkv"]) {
    check("本机绝对路径可作为 MKV 来源", isLocalChapterMkv(valid));
    check("MKV 无播放列表且回显同一文件", isChapterScanFor({ ...embedded, source: valid, playlistPath: valid }, " " + valid, null));
  }
  for (const invalid of ["clip.mkv", "C:clip.mkv", "file:///clip.mkv", "//host/share/clip.mkv",
    "\\\\server\\share\\clip.mkv", "\\\\.\\F:\\clip.mkv", "D:/bad.mkv.iso", "/tmp/\u0000.mkv", "D:/rips/../clip.mkv"]) {
    check("仅允许本地 MKV 绝对路径", !isLocalChapterMkv(invalid));
    check("拒绝非本机 MKV 来源", !isChapterScanFor({ ...embedded, source: invalid, playlistPath: invalid }, invalid, null));
  }
  check("MKV 不接受手选播放列表", !isChapterScanFor(embedded, path, 0));
  check("MKV 不接受旧光盘响应", !isChapterScanFor(scan, path, null));
  check("光盘不接受 MKV 响应", !isChapterScanFor(embedded, scan.source, null));
  check("相同文件名也要核对路径", !isChapterScanFor(embedded, "D:\\Rips\\演唱会.MKV", null));
  check("不同时间来源不可共用草稿", !sameChapterTimeline(embedded, scan));
  check("内嵌名变化不改变同一时间轴", sameChapterTimeline(embedded, { ...embedded, embeddedNames: ["a", "b", "c"] }));
  for (const change of [
    { source: "D:\\Rips\\演唱会.MKV" }, { playlistPath: "C:\\Rips\\another.mkv" }, { playlistId: "00000" },
    { timestampSource: "mpls" }, { timestampSource: "menu" }, { embeddedNames: ["a", "b"] },
    { embeddedNames: undefined }, { embeddedNames: ["a", null, "c"] as unknown as string[] },
    { playitems: [{}] as ChapterScanDto["playitems"] },
    { chapters: chapters.map((mark) => ({ ...mark, index: mark.index + 1 })) },
    { chapters: chapters.map((mark) => ({ ...mark, startNs: 0 })) },
    { chapters: chapters.map((mark) => ({ ...mark, durationNs: 0 })) },
    { chapters: chapters.map((mark) => ({ ...mark, durationNs: mark.durationNs + 1 })) },
    { totalDurationNs: chapters[2].startNs + 1 },
  ]) {
    const wrong = { ...embedded, ...change };
    check("错配扫描不被采用", !isChapterScanFor(wrong, path, null) && !sameChapterTimeline(embedded, wrong));
  }
  const rows = buildManualChapterRows(embedded);
  eq("内嵌名逐章对应，空位可补，内嵌默认形名称保持原值", rows.map((row) => [row.name, row.candidateSource, row.padded]),
    [["序章", "embedded", false], ["Chapter 2", null, true], ["Chapter 03", "embedded", false]]);
  eq("MPLS 不借用碰巧携带的内嵌名", buildManualChapterRows({ ...scan, embeddedNames: embedded.embeddedNames })[0].name, "Chapter 1");
  eq("内嵌章摘要标明时间来源", chapterScanSummary(embedded).includes("MKV 内嵌章节"), true);
  const read = buildChapterOcrRows(embedded, { ...ocr, candidates: makeCandidates(["a", "b", "c"]) });
  eq("首次直接 OCR 也只填内嵌空位", read.map((row) => row.name), ["序章", "b", "Chapter 03"]);
  const corrected = rows.map((row, i) => i ? row : { ...row, name: "手工校对", edited: true });
  const merged = buildChapterOcrRows(embedded, ocr, corrected);
  eq("重新 OCR 优先保留手改和内嵌名", merged.map((row) => row.name), ["手工校对", "The Journey", "Chapter 03"]);
  eq("手改可恢复最初的内嵌候选", resetChapterRowToCandidate(merged[0]).name, "序章");
  eq("命名草稿只借给同一 MKV", chapterNamesForSplit({ mkvPath: path, scan: embedded, rows: merged }, path, embedded).size, 2);
  eq("相同草稿和目标不能绕过扫描文件校验",
    chapterNamesForSplit({ mkvPath: "/wrong.mkv", scan: embedded, rows: merged }, "/wrong.mkv", embedded).size, 0);
  const available = chapterSplitNameSources(null, path, embedded, ["a", "b", "c"]);
  eq("逐章拆分可直接取内嵌名，跳过占位名", [...available.names], [[0, "序章"]]);
  eq("逐章拆分的盘表只填空位", [...available.guide], [[chapters[1].startNs, "b"]]);
  const cleared = rows.map((row, i) => i === 1 ? { ...row, edited: true, name: "" } : row);
  eq("校对稿故意清空的原位不可用于拆分填空",
    chapterSplitNameSources({ mkvPath: path, scan: embedded, rows: cleared }, path, embedded, ["a", "b", "c"]).guide.size, 0);
}

{
  const guide = { titleId: 0, kind: "Episode", name: "盘表测试", season: 1, episode: 5, endEpisode: 6, chapterNames: ["甲", "乙", "丙"] };
  check("绑定标题 0 时可用盘表", chapterGuideForTarget(guide, 0) === guide);
  check("历史已由父级单标题绑定", chapterGuideForTarget(guide, undefined) === guide);
  check("未确认归属、换标题、无匹配时不可复用", chapterGuideForTarget(guide, null) === null &&
    chapterGuideForTarget(guide, 5) === null && chapterGuideForTarget(undefined, 0) === null);
  const names = guide.chapterNames;
  const empty = buildManualChapterRows(scan);
  for (const mismatch of [[], ["甲", "乙"], [...names, "丁"]]) {
    const result = fillChapterGuideNames(scan, empty, mismatch);
    check("章数冲突完全不填", result.count === 0 && !result.aligned && result.rows === empty);
  }
  const stale = empty.map((row, i) => i === 1 ? { ...row, startNs: row.startNs + 1 } : row);
  check("同章数也不套用错位时间轴", !fillChapterGuideNames(scan, stale, names).aligned);
  check("盘表不填入超出总时长的原盘章点",
    !fillChapterGuideNames({ ...scan, totalDurationNs: chapters[2].startNs - 1 }, empty, names).aligned);
  const excluded = empty.map((row, i) => i !== 1 ? row : { ...row, exclusion: "manual" as const });
  const filled = fillChapterGuideNames(scan, excluded, ["", "乙", "  丙  "]);
  eq("空名称和排除行不会造成错位", filled.rows.map((row) => row.name), ["Chapter 1", "Chapter 2", "丙"]);
  eq("只有真正填入的名称计数", filled.count, 1);
  eq("盘表来源可见且不计为手改", [filled.rows[2].candidateSource, editedChapterRowCount(filled.rows)], ["disc_guide", 0]);
  eq("只按生效行写入原时间", buildChapterApplyPayload(filled.rows),
    [{ name: "Chapter 1", startNs: 0 }, { name: "丙", startNs: chapters[2].startNs }]);
  const protectedRows = buildChapterOcrRows(scan, { ...ocr, candidates: makeCandidates(["OCR", "中", "再见"]) }, filled.rows);
  eq("OCR 补空且保留已采用的盘表名", protectedRows.map((row) => row.name), ["OCR", "中", "丙"]);
  check("盘表不覆盖 OCR 或之前的盘表", fillChapterGuideNames(scan, protectedRows, names).rows === protectedRows);
  const manual = applyBatchPasteNames(empty, "手填").rows;
  manual[1] = { ...manual[1], edited: true, name: "" };
  eq("已填和手动清空均受保护", fillChapterGuideNames(scan, manual, names).rows.map((row) => row.name), ["手填", "", "丙"]);
  eq("来源数据中的空行不移位", fillChapterGuideNames(scan, empty, [" ", "乙", ""]).rows.map((row) => row.name), ["Chapter 1", "乙", "Chapter 3"]);
  eq("非法、过长、占位名不写入", fillChapterGuideNames(scan, empty, ["a\nb", "x".repeat(121), "Chapter 3"]).count, 0);
  eq("带尾标时不能仅对齐可见行", fillChapterGuideNames(trailingScan, buildManualChapterRows(trailingScan), ["甲", "乙"]).aligned, false);
  eq("软排除的尾标不会被盘表恢复", fillChapterGuideNames(trailingScan, buildManualChapterRows(trailingScan), names).rows[2].exclusion, "endMarker");
}

/* ─── 输出 ─────────────────────────────────────────────────────────────── */

if (failures.length > 0) {
  for (const failure of failures) console.error(`  - ${failure}`);
  throw new Error(`FAILED chapterOcr ${failures.length}/${assertions}`);
}
console.log(`✓ chapterOcr 单测通过（${assertions} 条断言）`);
