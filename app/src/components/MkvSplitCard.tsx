import { notifyCaptureHistoryChanged } from "../hooks/useCaptureHistoryRevision";
import { labels, tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactElement } from "react";
import { searchOwnsEscape } from "./SearchBar";
import { TaskDetails } from "./TaskDetails";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT,
  chapterGuideForTarget,
  chapterScanSummary,
  chapterSplitNameSources,
  isChapterScanFor,
  sameChapterTimeline,
  type ChapterOcrTitleBinding,
  chapterTitleMplsLabel,
  chapterTitleOptionLabel,
  describeChapterScanError,
  suggestChapterOcrTarget,
} from "../lib/chapterOcr";
import { formatBytes } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  MKV_SPLIT_PROGRESS_EVENT,
  chapterMkvSplit,
  chapterMkvSplitCancel,
  chapterScan,
  dialogPickFile,
  dialogPickFolder,
  openOutputDir,
  toErrorMessage,
} from "../lib/ipc";
import {
  MKV_SPLIT_NAMING_PRESETS,
  SHORT_PLAYITEM_SKIP_HINT,
  applyEpisodeTitleBatch,
  buildChapterCutPlan,
  buildManualCutPlan,
  buildMkvSplitRequest,
  buildPlayItemPlan,
  chooseDefaultSplitMode,
  computeEpisodeCountCuts,
  computeUniformChapterCuts,
  describeMkvSplitError,
  effectiveChapterMarks,
  formatManualTime,
  formatSplitClock,
  formatSplitDuration,
  formatSplitFileName,
  formatSplitTimestamp,
  guideEpisodeRange,
  manualStartsFromPlan,
  matchOnlineEpisodeTitles,
  mkvSplitErrorCode,
  parentDirOfPath,
  parseEpisodeTitleLine,
  resolveSplitOutputs,
  stemOfMkvPath,
  suggestAnimeChapterStride,
  suggestGuideChapterCuts,
  validateSplitPlan,
} from "../lib/mkvSplit";
import type {
  ManualSplitStart,
  MkvSplitMode,
  MkvSplitNamingPreset,
  OnlineEpisodeMatchMode,
  OnlineEpisodeTitleLang,
  ResolvedSplitOutput,
  SplitPlanSegment,
} from "../lib/mkvSplit";
import type {
  BdTitleDto,
  ChapterPlaylistCandidateDto,
  ChapterScanDto,
  MkvSplitOutputFileDto,
  MkvSplitProgressDto,
  MkvSplitResultDto,
} from "../lib/types";
import { ChapterDraft, useChapterFileActivity } from "./ChapterDraftScope";
import { ChapterTimelineSource, useChapterTimelineSource } from "./ChapterTimelineSource";
import { MkvManualCuts } from "./MkvManualCuts";
import { SegmentedControl } from "./SegmentedControl";
import { EpisodeLookup } from "./EpisodeLookup";
import { SplitEpisodeMetadata } from "./DiscMetadata";
import { splitEpisodeTargets } from "../lib/episodeMetadata";
import type { EpisodeCatalog } from "../lib/episodeMetadata";
import { MkvToolSetup, refreshToolStatus, useMkvTools } from "./MkvToolSetup";
import { MKV_SERVER_TOOL_HINTS, missingMkvTools, mkvToolSourceLabel } from "../lib/mkvTools";
import { MakemkvCopyButton } from "./makemkv/MakemkvCopyButton";
import { ExternalPlayActions } from "./ExternalPlayActions";
import "./MkvSplitCard.css";

/* ─── 对外契约（Wave C 可在行内 MKV 模式 / 独立本地 MKV 模式复用）────────── */

export interface MkvSplitCardStatus {
  state: "idle" | "planning" | "splitting" | "done";
  outputCount?: number;
}

export interface MkvSplitCardProps {
  /** 源 MKV 路径（行内模式传入固定路径；独立模式可传空串并在卡内浏览选择）。 */
  mkvPath: string;
  mkvFileName: string;
  /** 允许在卡内选择/更换源 MKV（独立模式为 true，结果行模式默认 false）。 */
  allowPickSourceMkv?: boolean;
  onPickMkv?: (path: string) => void;
  /** 与章节命名使用相同的盘片、抓取结果绑定。独立工具省略 resultTitle。 */
  sourceScope?: string;
  resultTitle?: ChapterOcrTitleBinding | null;
  guideMatch?: import("../lib/types").DiscGuideMatch | null;
  /** `chapter_scan` 来源：盘符 / ISO / BDMV 目录 / 本机 MKV。 */
  source: string;
  sourceReason: string | null;
  titles: BdTitleDto[] | null;
  selected: ReadonlySet<number>;
  busy: boolean;
  onNotify?: ((kind: "success" | "warn" | "error", title: string, message: string) => void) | null;
  onStatusChange?: (status: MkvSplitCardStatus) => void;
  /** 预填 Bangumi / TMDB 搜索框（只预填，绝不自动搜索）。 */
  keywordPrefill?: string | null;
  onClose?: () => void;
}

/* ─── 常量 / 小工具 ─────────────────────────────────────────────────────── */

const IS_TAURI_RUNTIME = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** Bangumi 标题语言开关。 */
const BGM_ONLINE_LANG_OPTIONS: ReadonlyArray<{
  value: OnlineEpisodeTitleLang;
  label: string;
}> = [
  { value: "cn_first", get label() { return tr("中文优先"); } },
  { value: "orig", get label() { return tr("原文标题"); } },
  { value: "bilingual", get label() { return tr("双语"); } },
];

const PROGRESS_PHASE_LABELS: Readonly<Record<string, string>> = labels({
  preparing: "准备",
  analyzing: "分析轨道与切点",
  extracting: "提取 FLAC 音轨",
  splitting: "分割中",
  audio: "无损重编码 FLAC",
  subtitles: "调整字幕时间",
  remuxing: "重新封装 MKV",
  verifying: "校验输出文件",
  finalizing: "收尾",
  done: "完成",
  cancelled: "已取消",
  error: "失败",
});

const TOOL_ERRORS: Readonly<Record<string, "mkvmergeAvailable" | "mkvextractAvailable" | "flacAvailable">> = {
  MKVTOOLNIX_DAMAGED: "mkvmergeAvailable",
  MKVMERGE_NOT_FOUND: "mkvmergeAvailable",
  MKVEXTRACT_NOT_FOUND: "mkvextractAvailable",
  FLAC_NOT_FOUND: "flacAvailable",
};

interface SegmentPatch {
  included?: boolean;
  mergeWithPrev?: boolean;
  episodeTitle?: string | null;
  customFileName?: string | null;
  /** 只有上次从校对稿填入、未经用户再改的名称可由下一次导入更新。 */
  fromChapter?: boolean;
}

function ChapterNamesButton({ scan, mkvPath, segments, patches, guideNames, disabled, apply }: {
  scan: ChapterScanDto;
  mkvPath: string;
  guideNames: readonly string[];
  segments: SplitPlanSegment[];
  patches: Record<string, SegmentPatch>;
  disabled: boolean;
  apply: (changes: Record<string, SegmentPatch>) => void;
}) {
  const draft = useContext(ChapterDraft);
  const { names, reviewed, guide } = chapterSplitNameSources(draft, mkvPath, scan, guideNames);
  if (!names.size && !guide.size) return null;
  const changes: Record<string, SegmentPatch> = {};
  const guideChanges: Record<string, SegmentPatch> = {};
  let applied = 0;
  for (const [index, segment] of segments.entries()) {
    const patch = patches[segment.id];
    if (!segment.included || segment.mergeWithPrev || segment.chapterCount !== 1 || segment.customFileName) continue;
    const start = scan.chapters[index].startNs;
    const guideName = guide.get(start);
    if (guideName && patch?.episodeTitle === undefined && !segment.episodeTitle) {
      guideChanges[segment.id] = { ...patch, episodeTitle: guideName, fromChapter: false };
    }
    const name = names.get(start);
    if (!name) continue;
    if (segment.episodeTitle === name) {
      if (patch?.fromChapter) applied++;
      continue;
    }
    if ((!reviewed || !patch?.fromChapter) && (patch?.episodeTitle !== undefined || segment.episodeTitle)) continue;
    changes[segment.id] = { ...patch, episodeTitle: name, fromChapter: true };
  }
  const count = Object.keys(changes).length;
  const guideCount = Object.keys(guideChanges).length;
  return (
    <>
      {count > 0 ? (
        <button type="button" className="btn small ghost" disabled={disabled}
          data-chapter-action="use-reviewed-names"
          onClick={() => apply(changes)}
          title={tr("按原始时间点填入，保留手动标题和文件名。跳过排除行和默认名。")}>
          {reviewed ? tr("用校对名称（{0}）", count) : tr("用内嵌名称（{0}）", count)}</button>
      ) : applied > 0 && <span className="muted" role="status">{tr("已填入 {0} 个校对名称", applied)}</span>}
      {guideCount > 0 && (
        <button type="button" className="btn small ghost" disabled={disabled}
          data-chapter-action="fill-guide-titles" onClick={() => apply(guideChanges)}>
          {tr("用盘表填空（{0}）", guideCount)}</button>
      )}
    </>
  );
}

function basenameOfPath(path: string): string {
  const trimmed = path.trim();
  if (trimmed === "") return "";
  return trimmed.split(/[\\/]/u).pop() ?? trimmed;
}

function equalCuts(left: readonly number[], right: readonly number[]): boolean {
  if (left.length !== right.length) return false;
  return left.every((value, index) => value === right[index]);
}

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(100, Math.max(0, Math.round(value)));
}

function outputDurationLabel(output: MkvSplitOutputFileDto): string {
  const measured = output.measuredDurationNs;
  if (measured != null && Number.isFinite(measured) && measured > 0) {
    return tr("实际 ") + formatSplitDuration(measured);
  }
  return output.durationNs == null ? tr("时长未知") : tr("预计 ") + formatSplitDuration(output.durationNs);
}

function formatElapsed(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  if (ms < 1000) return tr("不足 1 秒");
  const seconds = Math.round(ms / 1000);
  if (seconds < 60) return tr("{0} 秒", seconds);
  const minutes = Math.floor(seconds / 60);
  const rest = seconds % 60;
  return rest === 0 ? tr("{0} 分", minutes) : tr("{0} 分 {1} 秒", minutes, rest);
}

function padEpisode(number: number): string {
  return `E${String(Math.max(0, Math.trunc(number))).padStart(2, "0")}`;
}

/** 直读 MPLS 候选下拉文案：`00001.mpls · 1:12:00 · 3 片段 · 15 章`。 */
function directPlaylistOptionLabel(candidate: ChapterPlaylistCandidateDto): string {
  const fileName = candidate.fileName.trim() || `${candidate.playlistId}.mpls`;
  return tr("{0} · {1} · {2} 片段 · {3} 章", fileName, formatSplitClock(candidate.totalDurationNs), candidate.playitemCount, candidate.chapterCount);
}

/* ─── 卡片 ─────────────────────────────────────────────────────────────── */

/**
 * **按 MPLS 或内嵌章节分割 MKV** 的独立工作台。
 *
 * 默认使用只读 `chapter_scan`（MPLS PlayListMark / PlayItem 或 MKV 内嵌章节）：
 * - 多 m2ts Play-All 盘 → PlayItem 模式（短片段默认跳过，可勾选恢复/与上段合并）；
 * - 单 m2ts 多集动画盘 → 章节模式（推荐节奏 + 手动 ✂ 切点）；
 * - 需要微调或没有内嵌章节时，可在已读时长内编辑独立的拆分计划；
 * - 导出走 `chapter_mkv_split`，由后端按实际视频切点处理内嵌 FLAC 和跨集字幕。
 *
 * 所有计划/命名/校验都是 `lib/mkvSplit.ts` 纯函数；本组件只管理会话与展示。
 */
export function MkvSplitCard({
  mkvPath,
  mkvFileName,
  allowPickSourceMkv = false,
  onPickMkv,
  sourceScope: inputScope,
  resultTitle,
  guideMatch,
  source: inputSource,
  sourceReason: inputSourceReason,
  titles,
  selected,
  busy,
  onNotify = null,
  onStatusChange,
  keywordPrefill = null,
  onClose,
}: MkvSplitCardProps) {
  const { can, isWebUi, features } = useHostCapabilities();
  const exportAllowed = features.mkvSplit !== false && can("chapter_mkv_split");
  const flacSupported = exportAllowed && features.mkvSplitFlac !== false;
  const subtitlesSupported = exportAllowed && features.mkvSplitSubtitles !== false;
  const trueHdSupported = exportAllowed && (isWebUi
    ? features.mkvSplitTrueHdPreroll === true : features.mkvSplitTrueHdPreroll !== false);
  const canOpenOutputDir = can("open_output_dir");
  const idBase = useId();
  const targetTitleSelectId = `${idBase}-target-title`;
  const namingPresetId = `${idBase}-naming`;
  const startEpisodeId = `${idBase}-start-episode`;
  const outputDirId = `${idBase}-output-dir`;
  const overwriteId = `${idBase}-overwrite`;
  const customChaptersId = `${idBase}-custom-chapters`;

  const [localMkv, setLocalMkv] = useState(mkvPath);
  const sourceMkv = onPickMkv ? mkvPath : localMkv;
  const timeline = useChapterTimelineSource(sourceMkv, inputSource, inputSourceReason, inputScope);
  const { source, sourceReason, sourceScope, embedded } = timeline;
  // 显式选择同时记录标题和播放列表，避免同序号换盘错配。
  const [targetChoice, setTarget] = useState<(ChapterOcrTitleBinding & { scope: string }) | null>(null);
  const [scan, setScan] = useState<ChapterScanDto | null>(null);
  const [scanBusy, setScanBusy] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);
  const [mode, setMode] = useState<MkvSplitMode>("chapters");
  const [chapterCuts, setChapterCuts] = useState<number[]>([]);
  const [manualOpen, setManualOpen] = useState(false);
  const [manualDrafts, setManualDrafts] = useState<Record<string, ManualSplitStart[]>>({});
  const [manualPending, setManualPending] = useState(false);
  const [segmentOps, setSegmentOps] = useState<Record<string, SegmentPatch>>({});
  const [chapterHint, setChapterHint] = useState<string | null>(null);
  const [customChapters, setCustomChapters] = useState("5");

  const [episodePreset, setNamingPreset] = useState<MkvSplitNamingPreset>("stem_e");
  const [episodeStart, setEpisodeStart] = useState(1);
  // 试用逐章拆分时单独编号，回到分集预设可继续使用原来的集号、命名模板和匹配结果。
  const [chapterStart, setChapterStart] = useState<number | null>(null);
  const namingPreset = chapterStart === null ? episodePreset : "number";
  const startEpisode = chapterStart ?? episodeStart;
  const [season, setSeason] = useState(1);
  const beforeGuideNumbering = useRef<{ preset: MkvSplitNamingPreset; episode: number; season: number } | null>(null);
  const [numberedTitles, setNumberedTitles] = useState<{
    catalog: EpisodeCatalog;
    lang: OnlineEpisodeTitleLang;
  }>();
  const matchedCatalog = namingPreset === "number" ? undefined : numberedTitles?.catalog;
  const [outputDir, setOutputDir] = useState(() => parentDirOfPath(mkvPath));
  const [overwrite, setOverwrite] = useState(false);
  const [trueHdPreroll, setTrueHdPreroll] = useState(true);
  // Keep an explicit opt-out through rescans and edits, but not across files.
  useLayoutEffect(() => setTrueHdPreroll(true), [sourceMkv]);

  /** 未探测 MakeMKV 标题时的直读候选（后端直接扫描 BDMV/PLAYLIST/*.mpls）。 */
  const [directCandidates, setDirectCandidates] = useState<ChapterPlaylistCandidateDto[]>([]);
  /** 多候选时必须手选。切换源或 MKV 后重新发现。 */
  const [selectedDirectPlaylistId, setSelectedDirectPlaylistId] = useState<string | null>(null);

  /** 各集标题批量粘贴抽屉。 */
  const [titleBatchOpen, setTitleBatchOpen] = useState(false);
  const [titleBatchText, setTitleBatchText] = useState("");
  const [titleBatchHint, setTitleBatchHint] = useState<string | null>(null);

  /**
   * 在线分集标题抽屉（Bangumi / TMDB）。
   *
   * 硬性约束：**绝不自动联网**——只有用户点击「搜索」/ 点选条目时才发请求；
   * `keywordPrefill` 只写入输入框，不触发搜索。
   */
  const [onlineOpen, setOnlineOpen] = useState(false);
  const [onlineMatchMode, setOnlineMatchMode] =
    useState<OnlineEpisodeMatchMode>("by_number");
  const [bgmOnlineLang, setBgmOnlineLang] = useState<OnlineEpisodeTitleLang>("cn_first");
  /** 输出表里显式展开「完整文件名」编辑器的段（未展开时只显示实时预览）。 */
  const [fullNameEditors, setFullNameEditors] = useState<Record<string, boolean>>({});

  const { toolStatus, toolStatusBusy, toolStatusError } = useMkvTools();
  const [helperSetupOpen, setHelperSetupOpen] = useState<boolean | null>(null);
  const [pickBusy, setPickBusy] = useState(false);
  const [pickerError, setPickerError] = useState<string | null>(null);

  const [splitActive, setSplitActive] = useState(false);
  const [splitError, setSplitError] = useState<string | null>(null);
  const [splitResult, setSplitResult] = useState<MkvSplitResultDto | null>(null);
  const [progress, setProgress] = useState<MkvSplitProgressDto | null>(null);
  const [progressListenError, setProgressListenError] = useState<string | null>(null);
  const [cancelBusy, setCancelBusy] = useState(false);
  const [cancelRequested, setCancelRequested] = useState(false);
  const [cancelNotice, setCancelNotice] = useState<string | null>(null);
  const [openDirBusy, setOpenDirBusy] = useState(false);
  const [openDirError, setOpenDirError] = useState<string | null>(null);

  const sectionRef = useRef<HTMLElement | null>(null);
  const mountedRef = useRef(true);
  const splitActiveRef = useRef(false);
  const lastAutoScanKeyRef = useRef<string | null>(null);
  const lastMkvPathPropRef = useRef(mkvPath);
  const scanRequestRef = useRef(0);
  /** 每个生效输出的首领段文件名输入框（Enter 跳到下一集）。 */
  const leaderInputRefs = useRef<Map<number, HTMLInputElement>>(new Map());
  /** 每个生效输出的分集标题输入框（Enter 跳到下一集标题）。 */
  const episodeTitleInputRefs = useRef<Map<number, HTMLInputElement>>(new Map());
  const statusCallbackRef = useRef(onStatusChange);
  statusCallbackRef.current = onStatusChange;
  splitActiveRef.current = splitActive;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 已抓取文件只认同一份标题记录，独立工具允许精确文件名匹配。其余建议等用户选择。
  const mplsTitles = useMemo(
    () => embedded ? [] : (titles ?? []).filter((title) => title.sourceMpls !== null &&
      (resultTitle == null || title.id === resultTitle.titleId)),
    [embedded, resultTitle, titles],
  );
  const directMode = !embedded && resultTitle === undefined && mplsTitles.length === 0 &&
    sourceReason === null && source.trim() !== "";
  const suggestion = useMemo(
    () => suggestChapterOcrTarget({ titles, selected, mkvPath: sourceMkv }),
    [selected, sourceMkv, titles],
  );
  const automaticTitle = embedded ? null : resultTitle === undefined
    ? (suggestion.needsConfirm ? null : suggestion.title)
    : resultTitle === null ? null
    : mplsTitles.find((title) => title.sourceMpls === resultTitle.sourceMpls) ?? null;
  const sourceKey = JSON.stringify([mkvPath, sourceMkv, embedded, source, sourceReason, sourceScope,
    resultTitle === undefined, resultTitle?.titleId, resultTitle?.sourceMpls]);
  const target = targetChoice?.scope === sourceKey ? targetChoice : null;
  const effectiveTitle = target === null ? automaticTitle :
    mplsTitles.find((title) => title.id === target.titleId && title.sourceMpls === target.sourceMpls) ?? null;
  const needsTitleConfirm = !directMode && mplsTitles.length > 0 && effectiveTitle === null;
  const needsPlaylist = directMode && directCandidates.length > 1 && selectedDirectPlaylistId === null;
  const guideTitleId = embedded ? resultTitle && resultTitle.titleId : effectiveTitle?.id ?? null;
  const guide = chapterGuideForTarget(sourceMkv === mkvPath ? guideMatch : null, guideTitleId);
  const guideRange = useMemo(() => guideEpisodeRange(guide), [guide]);
  const guideCuts = useMemo(() => scan && suggestGuideChapterCuts(scan, guide), [guide, scan]);
  const guideCountMismatch = !!guide?.chapterNames?.length && !!scan && guide.chapterNames.length !== scan.chapters.length;
  const scanKey = JSON.stringify([sourceKey, directMode, effectiveTitle?.id, effectiveTitle?.sourceMpls]);
  const lastSourceKey = useRef(sourceKey);
  const lastScanKey = useRef(scanKey);

  const boundMkvName = basenameOfPath(sourceMkv) || mkvFileName.trim();
  const sourceStem = stemOfMkvPath(sourceMkv) || "episode";

  /* ─── 计划（纯函数；UI 只叠加勾选/合并/自定义名操作）──────────────────── */
  const sourceSegments = useMemo<SplitPlanSegment[]>(() => {
    if (scan === null) return [];
    if (mode === "playitems") return buildPlayItemPlan(scan);
    // 同一起点的终点也可能变化。只为完全相同的范围恢复用户的保留、改名和跳过选择。
    return buildChapterCutPlan(scan, chapterCuts).map((segment) => ({
      ...segment, id: segment.id + ":" + (segment.endNs ?? "end"),
    }));
  }, [uiLanguage(), chapterCuts, mode, scan]);

  const originalStarts = useMemo(() => scan ? manualStartsFromPlan(sourceSegments, scan.totalDurationNs) : [],
    [scan, sourceSegments]);
  const manualOnly = !!scan && scan.chapters.length === 0 && scan.playitems.length === 0;
  const manual = originalStarts.length > 0 && (manualOnly || manualOpen);
  // 只在同一时间轴内复用。返回相同的章节组合时，新加的切点仍引用原来的文件名。
  const manualKey = mode === "playitems" ? mode : "chapters:" + chapterCuts.join(",");
  const manualStarts = manualDrafts[manualKey] ?? originalStarts;
  const baseSegments = useMemo(() => manual && scan ? buildManualCutPlan(scan, manualStarts) : sourceSegments,
    [uiLanguage(), manual, manualStarts, scan, sourceSegments]);
  const perChapter = !manual && mode === "chapters" && baseSegments.length > 1 &&
    baseSegments.every((segment) => segment.chapterCount === 1);
  const plainNumbers = namingPreset === "number";
  const outputNumber = (number: number) => plainNumbers ? String(number).padStart(2, "0") : padEpisode(number);

  const { segments, outputs } = useMemo(() => {
    const plan = baseSegments.map((segment) => {
      const patch = segmentOps[segment.id];
      return patch === undefined ? segment : { ...segment, ...patch };
    });
    const naming = { preset: namingPreset, stem: sourceStem, startEpisode, season };
    const resolved = resolveSplitOutputs(plan, naming);
    if (!numberedTitles || namingPreset === "number") return { segments: plan, outputs: resolved };

    // 先按保留、跳过和合并确定集号，再从已选的作品中取标题。手动修改或清空的格子优先。
    const { patches } = matchOnlineEpisodeTitles(resolved, numberedTitles.catalog.episodes, {
      matchMode: "by_number",
      lang: numberedTitles.lang,
    });
    const segments = plan.map((segment) => {
      const auto = patches[segment.id];
      if (!auto || segmentOps[segment.id]?.episodeTitle !== undefined) return segment;
      return { ...segment, episodeTitle: auto.episodeTitle };
    });
    return { segments, outputs: resolveSplitOutputs(segments, naming) };
  }, [baseSegments, segmentOps, namingPreset, sourceStem, startEpisode, season, numberedTitles]);

  const segmentOutputMap = useMemo(() => {
    const map = new Map<string, { output: ResolvedSplitOutput; leader: boolean }>();
    for (const output of outputs) {
      output.segmentIds.forEach((segmentId, index) => {
        if (!map.has(segmentId)) {
          map.set(segmentId, { output, leader: index === 0 });
        }
      });
    }
    return map;
  }, [outputs]);

  const effectiveChapters = useMemo(
    () => (scan === null ? [] : effectiveChapterMarks(scan)),
    [scan],
  );
  const effectiveChapterCount = effectiveChapters.length;
  const trailingEndMarkIgnored =
    scan !== null && effectiveChapterCount < scan.chapters.length;
  const recommendation = useMemo(
    () => (scan === null || guide ? null : suggestAnimeChapterStride(scan)),
    [uiLanguage(), scan, guide],
  );
  const chapterCutSet = useMemo(() => new Set(chapterCuts), [chapterCuts]);
  const totalOutputDurationNs = useMemo(
    () => outputs.reduce((sum, output) => sum + Math.max(0, output.durationNs), 0),
    [outputs],
  );
  const validation = useMemo(
    () =>
      validateSplitPlan({
        sourceMkv,
        outputDir,
        outputs,
        totalDurationNs: scan?.totalDurationNs ?? null,
      }),
    [uiLanguage(), outputDir, outputs, scan?.totalDurationNs, sourceMkv],
  );

  const { needMerge: mkvmergeMissing, needExtract, needFlac } = missingMkvTools(toolStatus, "split");
  const mkvmergePath = toolStatus?.mkvmergePath?.trim() ?? "";
  const mkvmergeSourceLabel = mkvToolSourceLabel(toolStatus?.mkvmergeSource, toolStatus?.mkvmergeSourceLabel);
  const mkvmergeReady = toolStatus?.mkvmergeAvailable === true;
  const splitCode = splitError && mkvSplitErrorCode(splitError);
  const helperFailed = splitCode === "MKVEXTRACT_NOT_FOUND" || splitCode === "FLAC_NOT_FOUND";
  // 仅使用已核对过的当前 MKV。MPLS、旧宿主或缺少轨道表时，保持工具提示可选。
  const media = embedded && scan?.timestampSource === "mkv" && scan.source === sourceMkv.trim() ? scan : null;
  const hasFlac = (media?.flacTrackIds?.length ?? 0) > 0;
  const showFlac = flacSupported && (media?.flacTrackIds?.length !== 0 || helperFailed);
  const showSubtitles = subtitlesSupported && media?.subtitleTrackIds?.length !== 0;
  // A scan may omit all track hints when the table exceeds the preview budget.
  // The split engine still checks the actual MKV before applying this option.
  const trueHdUnknown = embedded
    ? !!media && media.flacTrackIds == null && media.subtitleTrackIds == null && media.trueHdTrackIds == null
    : scan?.timestampSource === "mpls";
  const showTrueHd = trueHdSupported && !!sourceMkv.trim() &&
    (trueHdUnknown || (media?.trueHdTrackIds?.length ?? 0) > 0);
  const missingHelpers = showFlac && [needExtract && "mkvextract", needFlac && "flac"].filter(Boolean).join(" + ");
  const helperNotice = missingHelpers && (hasFlac || helperFailed
    ? tr("拆分这个文件的 FLAC 音轨还需要 {0}。", missingHelpers)
    : tr("拆分含 FLAC 音轨的 MKV 还需 {0}，其他文件可直接拆分。", missingHelpers));
  const showHelperSetup = helperSetupOpen ?? hasFlac;
  const lastTools = useRef(toolStatus);
  useEffect(() => {
    const previous = lastTools.current;
    lastTools.current = toolStatus;
    const key = splitCode && TOOL_ERRORS[splitCode];
    // 只清除已确认修复的工具错误，保留其他失败详情和现有拆分计划。
    if (key && previous?.[key] === false && toolStatus?.[key] === true) setSplitError(null);
  }, [splitCode, toolStatus]);

  // 尚未设置切点是正常的编辑状态。引导下一步，避免把初始计划当成报错。
  const setupHint = !exportAllowed ? tr("当前仅可预览拆分计划，无法导出文件。")
    : !sourceMkv.trim() ? tr("请选择要拆分的 MKV 文件")
    : scanBusy ? tr("正在读取时间轴…")
    : needsPlaylist ? tr("请选择与文件对应的播放列表")
    : needsTitleConfirm ? tr("请选择与文件对应的目标标题")
    : scanError ? tr("请重新读取时间轴")
    : scan === null ? tr("请先读取时间轴")
    : manual && manualPending ? tr("请先完成或取消切点调整。")
    : !outputDir.trim() ? tr("请选择输出目录")
    : validation.needsCut && !validation.errors.length
      ? manual ? tr("请在时间轴上添加切点。")
        : mode === "chapters" ? tr("可按章拆分、套用分集方案或手动添加切点。")
        : tr("请按章节添加切点，或取消勾选不需要的片段。")
      : null;
  const fileBusy = useChapterFileActivity(splitActive ? "split" : pickBusy ? "pick" : null);
  const splitBlockReason = fileBusy ? fileBusy
    : pickBusy ? tr("正在选择 MKV 文件")
    : busy ? tr("当前有抓取或备份任务")
    : splitActive ? tr("正在拆分…")
    : setupHint ? setupHint
    : toolStatusBusy ? tr("正在准备 MKVToolNix")
    : !mkvmergeReady ? isWebUi ? MKV_SERVER_TOOL_HINTS.MKVMERGE_NOT_FOUND : tr("请安装 MKVToolNix 或选择已有目录")
    : hasFlac && helperNotice ? helperNotice
    : validation.errors[0] ?? null;
  const canSplit = validation.valid && splitBlockReason === null;
  const actionDisabled = busy || splitActive;
  const manualDisabled = actionDisabled || scanBusy || !!scanError || pickBusy || !!fileBusy;

  /* ─── 扫描 / 工具状态 ─────────────────────────────────────────────────── */
  const resetPlanState = useCallback(() => {
    scanRequestRef.current += 1;
    setScan(null);
    setChapterStart(null);
    // 盘表集号只属于当前文件的当前时间轴。换源时恢复套用前的命名设置。
    const previous = beforeGuideNumbering.current;
    if (previous) {
      setNamingPreset(previous.preset);
      setSeason(previous.season);
      setEpisodeStart(previous.episode);
      beforeGuideNumbering.current = null;
    }
    setNumberedTitles(undefined);
    setOverwrite(false);
    setTitleBatchOpen(false);
    setTitleBatchText("");
    setOnlineOpen(false);
    setScanBusy(false);
    setScanError(null);
    setChapterCuts([]);
    setManualOpen(false);
    setManualDrafts({});
    setManualPending(false);
    setSegmentOps({});
    setChapterHint(null);
    setTitleBatchHint(null);
    setFullNameEditors({});
    setSplitResult(null);
    setSplitError(null);
    setHelperSetupOpen(null);
    setProgress(null);
    setCancelNotice(null);
    setCancelRequested(false);
    setOpenDirError(null);
  }, []);

  // 换源先作废旧响应。显式选择也必须与原 MPLS 一致，不能只比较标题序号。
  useLayoutEffect(() => {
    if (lastScanKey.current === scanKey) return;
    if (lastSourceKey.current !== sourceKey) {
      lastSourceKey.current = sourceKey;
      if (lastMkvPathPropRef.current !== mkvPath) {
        lastMkvPathPropRef.current = mkvPath;
        if (!onPickMkv) setLocalMkv(mkvPath);
        setOutputDir(parentDirOfPath(mkvPath));
      }
      setTarget(null);
      setDirectCandidates([]);
      setSelectedDirectPlaylistId(null);
      setPickerError(null);
    }
    lastScanKey.current = scanKey;
    lastAutoScanKeyRef.current = null;
    resetPlanState();
  }, [mkvPath, onPickMkv, resetPlanState, scanKey, sourceKey]);

  const runScan = useCallback(async (auto: boolean, playlistId = selectedDirectPlaylistId) => {
    if (busy || splitActive || sourceReason !== null || !source.trim()) return;
    const mplsId = embedded ? null : directMode ? playlistId : effectiveTitle?.sourceMpls;
    if (!embedded && !directMode && mplsId == null) return;
    const request = ++scanRequestRef.current;
    lastAutoScanKeyRef.current = scanKey;
    setScanBusy(true);
    setScanError(null);
    setPickerError(null);
    try {
      const raw = await chapterScan(source.trim(), mplsId ?? null, embedded && source.trim() === sourceMkv.trim());
      if (!mountedRef.current || request !== scanRequestRef.current) return;
      // 部分宿主省略空数组。仅在无章 MKV 的拆分副本中补齐空名称，仍严格校验来源与时长。
      const dto = embedded && raw.chapters?.length === 0 && raw.embeddedNames === undefined
        ? { ...raw, embeddedNames: [] } : raw;
      if (!isChapterScanFor(dto, source, mplsId ?? null)) {
        if (embedded) throw new Error(tr("内嵌章节与当前 MKV 不匹配，请重新读取。"));
        throw new Error(tr("[MPLS_PLAYLIST_ID_MISMATCH] 时间轴与当前来源或播放列表不一致。"));
      }
      if (directMode && dto.candidates.length) setDirectCandidates(dto.candidates);
      if (directMode && playlistId === null && dto.candidates.length > 1) {
        setScan(null);
        return;
      }
      if (directMode) setSelectedDirectPlaylistId(dto.playlistId);
      if (!scan || !sameChapterTimeline(scan, dto) || scan.playitems.length !== dto.playitems.length ||
          scan.playitems.some((item, i) => item.clipId !== dto.playitems[i].clipId ||
            item.startNs !== dto.playitems[i].startNs || item.durationNs !== dto.playitems[i].durationNs)) {
        resetPlanState();
        setMode(chooseDefaultSplitMode(dto));
      }
      setScan(dto);
      if (!auto) onNotify?.("success", tr("已读取时间轴"),
        embedded ? chapterScanSummary(dto) : tr("{0} · {1} 个片段 · {2} 章", dto.playlistId ?? "MPLS", dto.playitems.length, dto.chapters.length));
    } catch (error) {
      if (!mountedRef.current || request !== scanRequestRef.current) return;
      const raw = toErrorMessage(error);
      setScanError(raw);
      if (!auto) onNotify?.("error", tr("读取时间轴失败"), describeChapterScanError(raw, embedded, isWebUi) ?? raw);
    } finally {
      if (mountedRef.current && request === scanRequestRef.current) setScanBusy(false);
    }
  }, [busy, directMode, effectiveTitle, embedded, isWebUi, onNotify, resetPlanState, scan, scanKey,
    selectedDirectPlaylistId, source, sourceMkv, sourceReason, splitActive]);

  const handleTitleChange = (value: string) => {
    if (directMode) {
      const next = value.trim() || null;
      if (selectedDirectPlaylistId === next) return;
      resetPlanState();
      setSelectedDirectPlaylistId(next);
      if (next) void runScan(false, next);
      return;
    }
    const title = value === "" ? null : mplsTitles.find((item) => item.id === Number(value));
    setTarget(title ? { scope: sourceKey, titleId: title.id, sourceMpls: title.sourceMpls } : null);
  };

  useEffect(() => {
    if (!IS_TAURI_RUNTIME || busy || splitActive || lastAutoScanKeyRef.current === scanKey) return;
    if (mkvPath !== sourceMkv && (!allowPickSourceMkv || !sourceMkv)) return;
    if (!embedded && !directMode && !effectiveTitle) return;
    // 新来源首次读取只发现候选，不能沿用上一张盘的手选编号。
    void runScan(true, null);
  }, [allowPickSourceMkv, busy, directMode, effectiveTitle, embedded, mkvPath, runScan, scanKey, sourceMkv, splitActive]);

  /* ─── 进度事件（整个挂载期监听；用 ref 门控避免旧任务污染）─────────────── */
  useEffect(() => {
    if (!IS_TAURI_RUNTIME) return;
    let disposed = false;
    let unlisten: UnlistenFn | null = null;
    listen<MkvSplitProgressDto>(MKV_SPLIT_PROGRESS_EVENT, (event) => {
      if (disposed || !splitActiveRef.current) return;
      setProgress(event.payload);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch((error: unknown) => {
        if (!disposed) setProgressListenError(toErrorMessage(error));
      });
    return () => {
      disposed = true;
      if (unlisten !== null) unlisten();
    };
  }, []);

  /* ─── 状态回调 ───────────────────────────────────────────────────────── */
  useEffect(() => {
    const callback = statusCallbackRef.current;
    if (callback === undefined) return;
    const state: MkvSplitCardStatus["state"] = splitActive
      ? "splitting"
      : splitResult !== null
        ? "done"
        : scan !== null
          ? "planning"
          : "idle";
    callback({
      state,
      outputCount: splitResult?.outputs.length ?? outputs.length,
    });
  }, [outputs.length, scan, splitActive, splitResult]);

  /** Esc：仅当焦点在本卡片内部且未隐藏时收起（避免保活隐藏实例或全局弹窗误收起；分割进行中不关闭）。 */
  useEffect(() => {
    if (onClose === undefined) return;
    const handleKeyDown = (event: KeyboardEvent): void => {
      if (event.key !== "Escape" || event.defaultPrevented || searchOwnsEscape(event)) return;
      if (splitActiveRef.current) return;
      const root = sectionRef.current;
      if (root === null || root.offsetParent === null) return;
      if (event.target instanceof Node && !root.contains(event.target)) return;
      onClose();
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [onClose]);

  /** Esc：在线标题抽屉优先关闭（不误收整卡/整抽屉）。 */
  useEffect(() => {
    if (!onlineOpen) return;
    const handleKeyDown = (event: KeyboardEvent): void => {
      if (event.key !== "Escape" || event.defaultPrevented || searchOwnsEscape(event)) return;
      if (event.target instanceof Element && event.target.closest('[role="dialog"]')) return;
      event.preventDefault();
      event.stopPropagation();
      setOnlineOpen(false);
    };
    window.addEventListener("keydown", handleKeyDown, true);
    return () => window.removeEventListener("keydown", handleKeyDown, true);
  }, [onlineOpen]);

  /* ─── 配置 / 计划交互 ─────────────────────────────────────────────────── */
  const applyCuts = useCallback((cuts: readonly number[]): void => {
    setChapterHint(null);
    // 不同快捷方式可能得到相同切点。重复套用要保留已编辑的标题和导出结果。
    if (equalCuts(chapterCuts, cuts)) return;
    setChapterCuts([...cuts]);
    setSplitResult(null);
    setSplitError(null);
  }, [chapterCuts]);

  const applyChaptersPerEpisode = useCallback(
    (perEpisode: number): void => {
      if (perEpisode === 1) {
        if (!perChapter) setChapterStart(1);
        setOnlineOpen(false);
      } else {
        setChapterStart(null);
      }
      setCustomChapters(String(perEpisode));
      applyCuts(computeUniformChapterCuts(effectiveChapterCount, perEpisode));
    },
    [applyCuts, effectiveChapterCount, perChapter],
  );

  const applyEpisodeCount = useCallback(
    (episodeCount: number): void => {
      setChapterStart(null);
      applyCuts(computeEpisodeCountCuts(effectiveChapterCount, episodeCount));
    },
    [applyCuts, effectiveChapterCount],
  );

  const applyCustomChapters = useCallback((): void => {
    if (effectiveChapterCount < 2) {
      setChapterHint(tr("有效章节不足 2 章，无法按章节拆分。"));
      return;
    }
    const parsed = Number(customChapters);
    if (!Number.isInteger(parsed) || parsed < 1 || parsed > effectiveChapterCount) {
      setChapterHint(tr("请输入 1–{0} 之间的章数。", effectiveChapterCount));
      return;
    }
    applyChaptersPerEpisode(parsed);
  }, [applyChaptersPerEpisode, customChapters, effectiveChapterCount]);

  const toggleChapterCut = useCallback((cutIndex: number): void => {
    const next = new Set(chapterCuts);
    if (next.has(cutIndex)) next.delete(cutIndex);
    else next.add(cutIndex);
    applyCuts(Array.from(next).sort((left, right) => left - right));
  }, [applyCuts, chapterCuts]);

  const handleModeChange = useCallback(
    (nextMode: MkvSplitMode): void => {
      if (nextMode === mode) return;
      setMode(nextMode);
      setChapterHint(null);
      setSplitResult(null);
      setSplitError(null);
    },
    [mode],
  );

  const patchSegment = useCallback((id: string, patch: SegmentPatch): void => {
    setSegmentOps((previous) => ({
      ...previous,
      [id]: { ...previous[id], ...patch,
        ...("episodeTitle" in patch || "customFileName" in patch ? { fromChapter: false } : {}) },
    }));
    setSplitResult(null);
    setSplitError(null);
  }, []);

  const toggleFullNameEditor = useCallback((id: string, currentlyOpen: boolean): void => {
    setFullNameEditors((previous) => ({ ...previous, [id]: !currentlyOpen }));
  }, []);

  /* ─── 各集标题批量粘贴 / Enter 跳到下一集 ─────────────────────────────── */
  const titleBatchTitles = useMemo(
    () =>
      titleBatchText
        .split(/\r?\n/u)
        .map(parseEpisodeTitleLine)
        .filter((title) => title !== ""),
    [titleBatchText],
  );
  const hasTitleOrCustomNames = useMemo(
    () =>
      segments.some(
        (segment) =>
          (segment.episodeTitle ?? "").trim() !== "" ||
          (segment.customFileName ?? "").trim() !== "",
      ),
    [segments],
  );

  const handleApplyEpisodeTitles = useCallback((): void => {
    if (actionDisabled) return;
    if (outputs.length === 0) {
      setTitleBatchHint(tr("没有可导出的片段，请先读取时间轴并保留至少一个片段。"));
      return;
    }
    const result = applyEpisodeTitleBatch(segments, outputs, titleBatchText, {
      preset: namingPreset,
      stem: sourceStem,
      startEpisode,
    });
    if (result.appliedCount === 0) {
      setTitleBatchHint(tr("没有可套用的标题，请粘贴至少一行内容。"));
      return;
    }
    setSegmentOps((previous) => {
      const next = { ...previous };
      for (const [segmentId, patch] of Object.entries(result.patches)) {
        next[segmentId] = { ...next[segmentId], ...patch, fromChapter: false };
      }
      return next;
    });
    setSplitResult(null);
    setSplitError(null);
    setTitleBatchHint(null);
    setTitleBatchOpen(false);
    onNotify?.(
      "success",
      tr("已套用标题"),
      tr("已为 {0} 个文件填入标题。", result.appliedCount),
    );
  }, [
    actionDisabled,
    namingPreset,
    onNotify,
    outputs,
    segments,
    sourceStem,
    startEpisode,
    titleBatchText,
  ]);

  const handleResetCustomNames = useCallback((): void => {
    setNumberedTitles(undefined);
    setSegmentOps((previous) => {
      let changed = false;
      const next: Record<string, SegmentPatch> = {};
      for (const [segmentId, patch] of Object.entries(previous)) {
        if (!("customFileName" in patch) && !("episodeTitle" in patch)) {
          next[segmentId] = patch;
          continue;
        }
        changed = true;
        const rest = { ...patch };
        delete rest.customFileName;
        delete rest.episodeTitle;
        delete rest.fromChapter;
        if (Object.keys(rest).length > 0) next[segmentId] = rest;
      }
      return changed ? next : previous;
    });
    setFullNameEditors({});
    setSplitResult(null);
    setSplitError(null);
    setTitleBatchHint(null);
    onNotify?.(
      "success",
      tr("已清空标题/恢复默认"),
      tr("已清除标题与自定义文件名。"),
    );
  }, [onNotify]);

  /** Enter：聚焦并全选下一个生效输出的指定输入框（标题 / 文件名共用）。 */
  const focusNextOutputInput = useCallback(
    (fromEpisodeIndex: number, refs: Map<number, HTMLInputElement>): void => {
      if (outputs.length === 0) return;
      const position = outputs.findIndex(
        (output) => output.episodeIndex === fromEpisodeIndex,
      );
      if (position < 0) return;
      for (let offset = 1; offset <= outputs.length; offset += 1) {
        const candidate = outputs[(position + offset) % outputs.length];
        const input = refs.get(candidate.episodeIndex);
        if (input !== undefined && !input.disabled) {
          input.focus();
          input.select();
          return;
        }
      }
    },
    [outputs],
  );

  const focusNextEpisodeFileName = useCallback(
    (fromEpisodeIndex: number): void => {
      focusNextOutputInput(fromEpisodeIndex, leaderInputRefs.current);
    },
    [focusNextOutputInput],
  );

  const focusNextEpisodeTitle = useCallback(
    (fromEpisodeIndex: number): void => {
      focusNextOutputInput(fromEpisodeIndex, episodeTitleInputRefs.current);
    },
    [focusNextOutputInput],
  );

  /* ─── 在线标题抽屉：仅用户点击时联网 ───────────────────────────────────── */
  const applyOnlineTitles = useCallback(
    (
      match: ReturnType<typeof matchOnlineEpisodeTitles>,
      catalog: EpisodeCatalog,
    ): void => {
      if (actionDisabled || match.matchedCount === 0) return;
      setSeason(catalog.season);
      if (namingPreset === "number") {
        setChapterStart(null);
        setEpisodeStart(startEpisode);
        setNamingPreset("stem_s01e");
      }
      const byNumber = onlineMatchMode === "by_number";
      setNumberedTitles(byNumber ? { catalog, lang: catalog.source === "TMDB" ? "orig" : bgmOnlineLang } : undefined);
      setSegmentOps((previous) => {
        const next = { ...previous };
        for (const [segmentId, patch] of Object.entries(match.patches)) {
          next[segmentId] = { ...next[segmentId], ...patch, fromChapter: false };
          if (byNumber) delete next[segmentId].episodeTitle;
        }
        return next;
      });
      setSplitResult(null);
      setSplitError(null);
      setOnlineOpen(false);
      onNotify?.(
        "success",
        tr("已填入在线分集标题"),
        tr("{0}：已为 {1} 集填入标题。", catalog.source, match.matchedCount),
      );
    },
    [actionDisabled, onlineMatchMode, bgmOnlineLang, namingPreset, onNotify, startEpisode],
  );

  const handlePickSourceMkv = useCallback(async (): Promise<void> => {
    if (actionDisabled || pickBusy || fileBusy) return;
    setPickBusy(true);
    setPickerError(null);
    try {
      const picked = await dialogPickFile({
        title: tr("选择源 MKV"),
        defaultPath: parentDirOfPath(sourceMkv) || null,
        filters: [{ name: tr("Matroska 视频"), extensions: ["mkv"] }],
      });
      if (picked === null || !mountedRef.current || lastSourceKey.current !== sourceKey || picked === sourceMkv) return;
      if (onPickMkv) onPickMkv(picked);
      else {
        setLocalMkv(picked);
        setOutputDir(parentDirOfPath(picked));
      }
    } catch (error) {
      if (mountedRef.current) setPickerError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setPickBusy(false);
    }
  }, [actionDisabled, fileBusy, onPickMkv, pickBusy, sourceKey, sourceMkv]);

  const handlePickOutputDir = useCallback(async (): Promise<void> => {
    if (actionDisabled) return;
    setPickerError(null);
    try {
      const picked = await dialogPickFolder({
        title: tr("选择 MKV 输出目录"),
        defaultPath: outputDir.trim() || parentDirOfPath(sourceMkv) || null,
      });
      if (picked !== null && mountedRef.current && lastSourceKey.current === sourceKey) setOutputDir(picked);
    } catch (error) {
      if (mountedRef.current) setPickerError(toErrorMessage(error));
    }
  }, [actionDisabled, outputDir, sourceKey, sourceMkv]);

  /* ─── 导出 / 取消 / 打开目录 ──────────────────────────────────────────── */
  const handleSplit = useCallback(async (): Promise<void> => {
    if (!canSplit || splitActiveRef.current) return;
    const generation = scanRequestRef.current;
    const request = buildMkvSplitRequest({
      sourceMkv,
      outputDir,
      outputs,
      totalDurationNs: scan?.totalDurationNs ?? null,
      overwrite,
      trueHdPreroll: showTrueHd && trueHdPreroll,
    });

    splitActiveRef.current = true;
    setSplitActive(true);
    setSplitError(null);
    setSplitResult(null);
    setCancelNotice(null);
    setCancelRequested(false);
    setOpenDirError(null);
    setProgress(null);

    try {
      const result = await chapterMkvSplit(request);
      notifyCaptureHistoryChanged();
      if (!mountedRef.current || generation !== scanRequestRef.current) return;
      setSplitResult(result);
      if (result.warnings.length > 0) {
        onNotify?.(
          "warn",
          tr("MKV 无损分割完成（有警告）"),
          tr("已导出 {0} 个 MKV，请查看警告详情。", result.outputs.length),
        );
      } else {
        onNotify?.(
          "success",
          tr("MKV 无损分割完成"),
          tr("已导出 {0} 个 MKV。", result.outputs.length),
        );
      }
    } catch (error) {
      if (!mountedRef.current || generation !== scanRequestRef.current) return;
      const raw = toErrorMessage(error);
      const code = mkvSplitErrorCode(raw);
      if (code === "MKV_SPLIT_CANCELLED") {
        setCancelNotice(describeMkvSplitError(raw) ?? raw);
        onNotify?.("warn", tr("已取消 MKV 分割"), tr("未完成的临时文件已清理。"));
      } else {
        setSplitError(raw);
        if (code && TOOL_ERRORS[code]) {
          if (TOOL_ERRORS[code] !== "mkvmergeAvailable") setHelperSetupOpen(true);
          void refreshToolStatus();
        }
        onNotify?.("error", tr("MKV 无损分割失败"), describeMkvSplitError(raw, isWebUi) ?? raw);
      }
    } finally {
      splitActiveRef.current = false;
      if (mountedRef.current) setSplitActive(false);
    }
  }, [
    canSplit,
    isWebUi,
    onNotify,
    outputDir,
    outputs,
    overwrite,
    showTrueHd,
    trueHdPreroll,
    scan?.totalDurationNs,
    sourceMkv,
  ]);

  const handleCancelSplit = useCallback(async (): Promise<void> => {
    if (!splitActive || cancelBusy || cancelRequested) return;
    setCancelBusy(true);
    setCancelNotice(null);
    try {
      const sent = await chapterMkvSplitCancel();
      if (!mountedRef.current) return;
      if (sent) {
        setCancelRequested(true);
        setCancelNotice(
          tr("已请求取消，正在清理临时文件。"),
        );
        onNotify?.("warn", tr("正在取消 MKV 分割"), tr("正在结束分割…"));
      } else {
        setCancelNotice(tr("当前没有进行中的分割任务。"));
        onNotify?.("warn", tr("没有进行中的分割"), tr("当前没有进行中的分割任务。"));
      }
    } catch (error) {
      if (mountedRef.current) setSplitError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setCancelBusy(false);
    }
  }, [cancelBusy, cancelRequested, onNotify, splitActive]);

  const handleOpenOutputDir = useCallback(async (): Promise<void> => {
    if (openDirBusy) return;
    const dir = splitResult?.outputDir.trim() || outputDir.trim();
    if (dir === "") {
      setOpenDirError(tr("输出目录为空，无法打开。"));
      return;
    }
    setOpenDirBusy(true);
    setOpenDirError(null);
    try {
      const message = await openOutputDir(dir);
      if (!mountedRef.current) return;
      onNotify?.("success", tr("已打开输出目录"), message);
    } catch (error) {
      if (mountedRef.current) setOpenDirError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setOpenDirBusy(false);
    }
  }, [onNotify, openDirBusy, outputDir, splitResult]);

  /* ─── 展示派生 ───────────────────────────────────────────────────────── */
  const progressPercent = clampPercent(progress?.percent ?? 0);
  const { flacTrackCount = 0, subtitleTrackCount = 0 } = splitResult ?? {};
  const rebuiltTracks = [
    flacTrackCount > 0 && tr("已无损重编码 {0} 条 FLAC 音轨", flacTrackCount),
    subtitleTrackCount > 0 && tr("已重建 {0} 条字幕轨", subtitleTrackCount),
  ].filter(Boolean).join(" · ");
  const firstGeneratedName = outputs[0]?.fileName ?? "";
  const scanSummary =
    scan === null
      ? null
      : embedded && !scan.chapters.length ? tr("无内嵌章节 · 总时长 {0}", formatManualTime(scan.totalDurationNs))
      : embedded ? chapterScanSummary(scan)
      : tr("{0} · 总时长 {1} · {2} 个片段 · {3} 章", scan.playlistId !== null
            ? `${scan.playlistId}.mpls`
            : (scan.playlistPath.split(/[\\/]/u).pop() ?? "MPLS"), formatSplitClock(scan.totalDurationNs), scan.playitems.length, scan.chapters.length);

  const showMerge = mode === "playitems" && segments.length > 1;
  const firstIncluded = segments.findIndex((segment) => segment.included);
  const rangeTime = manual ? formatManualTime : formatSplitClock;
  const rangeDetail = manual ? formatManualTime : formatSplitTimestamp;
  const skippedSegments = segments.filter((segment) => !segment.included).length;
  const canInspectPlan = scan !== null;
  const recommendedCutsApplied = recommendation !== null && equalCuts(
    chapterCuts, computeUniformChapterCuts(effectiveChapterCount, recommendation.chaptersPerEpisode),
  );
  const guideNumbersApplied = guideRange && startEpisode === guideRange.episode &&
    namingPreset === "stem_s01e" && season === guideRange.season;
  const guideCutsApplied = mode === "chapters" && guideCuts && equalCuts(chapterCuts, guideCuts);

  const renderRawError = (
    title: string,
    raw: string,
    hint: string | null,
  ): ReactElement => (
    <div className="mkv-split-error" role="alert">
      <div className="mkv-split-error-head">
        <strong>{title}</strong>
        <MakemkvCopyButton text={raw} label={tr("错误原文")} />
      </div>
      {hint !== null && <p className="mkv-split-error-hint">{hint}</p>}
      <pre className="mkv-split-error-raw">{raw}</pre>
    </div>
  );

  /** 在线匹配预览 + 匹配方式 + 一键填入（Bangumi / TMDB 共用）。 */
  const renderOnlineMatch = (
    match: ReturnType<typeof matchOnlineEpisodeTitles>,
    catalog: EpisodeCatalog,
  ): ReactElement => (
    <div className="mkv-split-online-panel">
      <div className="mkv-split-online-preview-head">
        <span>
          {tr("已匹配")} <strong>{match.matchedCount}</strong> / {outputs.length} {tr("集")}
        </span>
        <span>{tr("填入标题后可在下方预览文件名")}</span>
      </div>
      <div className="mkv-split-online-chips" aria-label={tr("分集标题匹配预览")}>
        {match.preview.length === 0 ? (
          <span className="mkv-split-online-empty">{tr("先读取时间轴并保留片段。")}</span>
        ) : (
          match.preview.map((item) => (
            <span
              key={item.episodeNumber}
              className={`mkv-split-online-chip${item.matchedTitle === null ? " is-miss" : ""}`}
              title={
                item.matchedTitle === null
                  ? tr("{0}：来源中没有对应集号", padEpisode(item.episodeNumber))
                  : `${padEpisode(item.episodeNumber)} → ${item.matchedTitle}`
              }
            >
              <span className="mkv-split-online-chip-ep mono">
                {padEpisode(item.episodeNumber)}
              </span>
              <span className="mkv-split-online-chip-arrow" aria-hidden="true">
                →
              </span>
              <span className="mkv-split-online-chip-title">
                {item.matchedTitle ?? tr("未匹配")}
              </span>
            </span>
          ))
        )}
      </div>
      <div className="mkv-split-online-actions">
        <button
          type="button"
          className="btn small"
          onClick={() => applyOnlineTitles(match, catalog)}
          disabled={actionDisabled || match.matchedCount === 0}
        >
          {tr("填入 {0} 集标题", match.matchedCount)}
        </button>
        <span className="mkv-split-note">{tr("同步集名和季号，保留切点。")}</span>
      </div>
    </div>
  );

  return (
    <section
      ref={sectionRef}
      className="mkv-split"
      data-timeline={embedded ? "mkv" : "mpls"}
      aria-label={manual ? tr("按手动切点分割 MKV") : embedded ? tr("按内嵌章节分割 MKV") : tr("按 MPLS 分割 MKV")}
      aria-busy={splitActive}
    >

      <header className="mkv-split-head">
        <div className="mkv-split-head-main">
          <h3 className="mkv-split-title">{tr("无损拆分 MKV")}</h3>
          <div className="mkv-split-source">
            {boundMkvName && (
              <span className="mkv-split-mkv-name" title={sourceMkv.trim()}>{boundMkvName}</span>
            )}
            {allowPickSourceMkv && (
              <button
                type="button"
                className={boundMkvName ? "btn small ghost" : "btn small"}
                onClick={() => void handlePickSourceMkv()}
                disabled={actionDisabled || pickBusy || !!fileBusy}
                title={fileBusy ?? undefined}
              >
                {pickBusy ? tr("选择中…") : sourceMkv.trim() === "" ? tr("选择源 MKV…") : tr("更换源 MKV…")}
              </button>
            )}
          </div>
        </div>

        <div className="mkv-split-head-controls">
          {(!scan || timeline.canChoose) &&
            <ChapterTimelineSource timeline={timeline} disabled={actionDisabled || pickBusy || !!fileBusy} />}
          {!embedded && <label className="mkv-split-title-select" htmlFor={targetTitleSelectId}>
            <span>{directMode ? tr("播放列表") : tr("目标标题")}</span>
            <select
              id={targetTitleSelectId}
              value={
                directMode
                  ? (selectedDirectPlaylistId ?? "")
                  : effectiveTitle ? String(effectiveTitle.id) : ""
              }
              onChange={(event) => handleTitleChange(event.target.value)}
              disabled={directMode ? splitActive : mplsTitles.length === 0 || splitActive}
              title={directMode ? tr("选择与 MKV 对应的播放列表") : mplsTitles.length === 0 ? tr("暂无可用标题") : tr("选择目标标题")}
            >
              {directMode ? (
                <>
                  <option value="">
                    {directCandidates.length ? tr("请选择播放列表…") : tr("发现播放列表…")}
                  </option>
                  {directCandidates.map((candidate) => (
                    <option key={candidate.playlistId} value={candidate.playlistId}>
                      {directPlaylistOptionLabel(candidate)}
                    </option>
                  ))}
                </>
              ) : (
                <>
                  <option value="">
                    {mplsTitles.length === 0
                      ? tr("暂无可用标题")
                      : resultTitle === undefined && suggestion.title !== null
                        ? tr("请选择（建议 #{0}）", suggestion.title.id)
                        : tr("请选择目标标题…")}
                  </option>
                  {mplsTitles.map((title) => (
                    <option key={title.id} value={String(title.id)}>
                      {chapterTitleOptionLabel(title)}
                    </option>
                  ))}
                </>
              )}
            </select>
          </label>}
          <button
            type="button"
            className={`btn small mkv-split-scan ${scan ? "ghost" : "primary"}`}
            onClick={() => void runScan(false)}
            disabled={
              actionDisabled ||
              scanBusy ||
              sourceReason !== null ||
              source.trim() === "" ||
              needsPlaylist || (!embedded && !directMode && effectiveTitle === null)
            }
            title={embedded ? tr("读取 MKV 时长和内嵌章节") : tr("读取 MPLS 时间线")}
          >
            {scanBusy ? tr("读取中…") : scan !== null ? tr("重新读取") : tr("读取时间轴")}
          </button>
          {onClose !== undefined && (
            <button
              type="button"
              className="icon-close"
              onClick={onClose}
              disabled={splitActive}
              aria-label={tr("收起")}
              title={tr("收起 (Esc)")}
            >
              ×
            </button>
          )}
        </div>
      </header>

      <div className="mkv-split-head-meta">
        {target && effectiveTitle && <span>{tr("已手动选定")}</span>}
        {needsPlaylist && <span className="mkv-split-warn">{tr("请选择此 MKV 对应的播放列表")}</span>}
        {needsTitleConfirm && (
          <span className="mkv-split-warn" title={tr(CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT)}>
            {tr("请选择此 MKV 对应的标题")}
          </span>
        )}
        {effectiveTitle !== null && scan === null && (
          <span className="mono">
            MPLS {chapterTitleMplsLabel(effectiveTitle)}
          </span>
        )}
        {scanSummary !== null && <span className="mkv-split-meta-text">{scanSummary}</span>}
        {trailingEndMarkIgnored && (
          <span className="mkv-split-warn">
            {tr("已忽略末尾结束标记（距片尾 ≤2 秒）")}
          </span>
        )}
        {mkvmergeReady && (
          <span className="mkv-split-tool-ready" title={mkvmergePath || undefined}>
            {tr("mkvmerge 就绪")}
          </span>
        )}
        {mkvmergeReady && (mkvmergePath !== "" || mkvmergeSourceLabel !== "") && (
          <span className="mkv-split-tool-path mono" title={mkvmergePath || mkvmergeSourceLabel}>
            {mkvmergePath || mkvmergeSourceLabel}
          </span>
        )}
        {toolStatusBusy && <span className="mkv-split-meta-text">{tr("检测 mkvmerge…")}</span>}
        {mkvmergeReady && helperNotice && (!helperFailed || isWebUi) && !toolStatusError && (
          <details className="mkv-split-helpers" open={showHelperSetup}
            onToggle={(event) => setHelperSetupOpen(event.currentTarget.open)}>
            <summary>{helperNotice}</summary>
            {showHelperSetup && <MkvToolSetup purpose="split" disabled={actionDisabled} />}
          </details>
        )}
      </div>

      {sourceReason !== null && (
        <div className="mkv-split-banner is-warn" role="status">
          <div className="mkv-split-banner-copy">
            <strong>{tr("章节扫描来源不可用")}</strong>
            <span>{sourceReason}</span>
          </div>
        </div>
      )}

      {busy && (
        <div className="mkv-split-banner is-warn" role="status">
          <div className="mkv-split-banner-copy">
            <strong>{tr("当前有抓取/备份任务进行中")}</strong>
            <span>{tr("读取与导出将在任务结束后可用。")}</span>
          </div>
        </div>
      )}

      {exportAllowed && mkvmergeMissing && (
        <div className="mkv-split-banner is-warn" role="status">
          <div className="mkv-split-banner-copy">
            <strong>{tr("无损拆分需要 MKVToolNix")}</strong>
            <span>{tr("安装后可直接使用当前拆分计划。")}</span>
          </div>
          <MkvToolSetup purpose="split" disabled={actionDisabled} />
        </div>
      )}

      {exportAllowed && toolStatusError !== null && (
        <>
          {renderRawError(tr("检测 mkvmerge 失败"), toolStatusError, isWebUi
            ? tr("请检查服务器上的 MKVToolNix。") : tr("可在运行环境中选择已有目录。"))}
          {!mkvmergeMissing && <MkvToolSetup purpose="split" disabled={actionDisabled} />}
        </>
      )}

      {pickerError !== null &&
        renderRawError(tr("文件选择失败"), pickerError, tr("请确认路径存在且应用有访问权限。"))}

      {scanError !== null &&
        renderRawError(
          tr("读取时间轴失败"),
          scanError,
          describeChapterScanError(scanError, embedded, isWebUi) ?? tr("请确认来源仍可访问。"),
        )}

      {scanBusy && (
        <div className="mkv-split-loading" role="status">
          <span className="mkv-split-spinner" aria-hidden="true" />
          <span>{embedded ? tr("正在读取时间轴…") : tr("正在读取 MPLS 时间线…")}</span>
        </div>
      )}

      {/* ─── 视觉时间轴 ─────────────────────────────────────────────────── */}
      <div className="mkv-split-section">
        <div className="mkv-split-section-head">
          <div className="mkv-split-section-title">
            <strong>{tr("时间轴")}</strong>
            {originalStarts.length > 0 && !manualOnly && (
              <button type="button" className="btn small ghost mkv-manual-toggle"
                aria-pressed={manual} disabled={manualDisabled || manualPending}
                title={manual ? tr("返回原拆分方案，保留手动切点。") : tr("从当前拆分方案开始微调，原章节不变。")}
                onClick={() => {
                  setManualOpen(!manual);
                  setSplitResult(null);
                  setSplitError(null);
                }}>
                {tr("手动切点")}
              </button>
            )}
            {manual && <span className="mkv-split-note">
              {manualOnly && <>{tr("手动切点")} · </>}{tr("{0} 个切点", manualStarts.length - 1)}
            </span>}
          </div>
          {canInspectPlan && (
            <div className="mkv-split-timeline-legend">
              <span>{tr("{0} 个文件", outputs.length)}</span>
              {skippedSegments > 0 && <span>{tr("· 已跳过 {0} 段", skippedSegments)}</span>}
            </div>
          )}
        </div>

        {segments.length === 0 ? (
          <div className="mkv-split-timeline-empty">
            {canInspectPlan
              ? tr("当前模式没有可分割片段，请切换模式或调整切点。")
              : tr("读取后显示时间轴。")}
          </div>
        ) : (
          <div className={manual ? "mkv-split-editing" : undefined}>
            <div className="mkv-split-timeline" role="list"
              aria-label={manual ? tr("手动切点") : embedded ? tr("MKV 内嵌章节") : tr("MPLS 分割时间轴")}>
              {segments.map((segment) => {
                const mapped = segmentOutputMap.get(segment.id);
                const label = !segment.included
                  ? tr("跳过")
                  : mapped === undefined
                    ? "—"
                    : mapped.leader
                      ? outputNumber(mapped.output.episodeNumber)
                      : `+${outputNumber(mapped.output.episodeNumber)}`;
                const endText =
                  segment.endNs === null
                    ? "EOF"
                    : rangeDetail(segment.endNs);
                const tooltip = `${label} · ${rangeDetail(
                  segment.startNs,
                )} → ${endText} (${formatSplitDuration(
                  segment.durationNs,
                )}) · ${segment.sourceLabel}${
                  segment.chapterCount > 0 ? tr(" · {0} 章", segment.chapterCount) : ""
                }${segment.autoSkippedReason !== null ? ` · ${tr(SHORT_PLAYITEM_SKIP_HINT)}` : ""}`;
                return (
                  <div
                    key={segment.id}
                    role="listitem"
                    className={`mkv-split-timeline-seg${
                      !segment.included
                        ? " is-skip"
                        : mapped !== undefined && mapped.leader
                          ? " is-on"
                          : " is-merged"
                    }`}
                    data-tone={mapped && mapped.output.episodeIndex % 3}
                    style={{ flexGrow: Math.max(1, segment.durationNs) }}
                    title={tooltip}
                    aria-label={tooltip}
                  >
                    <span>{label}</span>
                  </div>
                );
              })}
            </div>
            {manual && scan && <MkvManualCuts
              key={JSON.stringify([scanKey, scan.playlistId, scan.totalDurationNs, manualOnly])}
              totalNs={scan.totalDurationNs} starts={manualStarts}
              original={originalStarts} segments={segments} disabled={manualDisabled} onPending={setManualPending}
              onChange={(next) => {
                setManualDrafts((drafts) => ({ ...drafts, [manualKey]: next }));
                setSplitResult(null);
                setSplitError(null);
              }} />}
          </div>
        )}

        {scan !== null && scan.warnings.length > 0 && (
          <details className="mkv-split-diagnostics">
            <summary>{tr("时间轴警告（{0}）", scan.warnings.length)}</summary>
            <ul>
              {scan.warnings.map((warning, index) => (
                <li key={`${index}-${warning}`}>{warning}</li>
              ))}
            </ul>
          </details>
        )}
      </div>

      {/* ─── 模式切换 ───────────────────────────────────────────────────── */}
      {!manual && !embedded && <div className="mkv-split-mode-row">
        <SegmentedControl<MkvSplitMode> underline label={tr("MKV 切分模式")} value={mode}
          disabled={scan === null || actionDisabled} onChange={handleModeChange}
          options={[
            { value: "playitems", label: tr("按片段（{0} 段）", scan?.playitems.length ?? 0) },
            { value: "chapters", label: tr("按章节（{0} 章）", effectiveChapterCount) },
          ]} />
        {showMerge && <p className="mkv-split-mode-note">{tr("短片段可勾选恢复，也可并入上段。")}</p>}
      </div>}

      {!manual && scan && !scanError && guide && (guideRange || guideCountMismatch || (perChapter && guide.chapterNames.length > 0)) && (
        <div className="mkv-split-head-meta mkv-split-guide" role="group" aria-label={tr("盘表")}>
          <strong>{tr("盘表 · {0}", guide.name.trim() || tr("标题 #{0}", guide.titleId))}</strong>
          {guideRange && <>
            <span className="mono">
              {"S" + String(guideRange.season).padStart(2, "0")}
              {padEpisode(guideRange.episode)}–{padEpisode(guideRange.endEpisode)}
            </span>
            <button type="button" className="btn small ghost" data-chapter-action="guide-numbering"
              disabled={actionDisabled || scanBusy || !!guideNumbersApplied}
              onClick={() => {
                beforeGuideNumbering.current ??= { preset: episodePreset, episode: episodeStart, season };
                setChapterStart(null);
                setEpisodeStart(guideRange.episode);
                if (guideRange.season !== season) setNumberedTitles(undefined);
                setSeason(guideRange.season);
                setNamingPreset("stem_s01e");
                setSplitResult(null);
                setSplitError(null);
              }}>{guideNumbersApplied ? tr("已采用集号") : tr("套用集号")}</button>
            {guideCuts && (
              <button type="button" className="btn small ghost" data-chapter-action="guide-cuts"
                disabled={actionDisabled || scanBusy || !!guideCutsApplied}
                title={guideCuts.map((index) => formatSplitTimestamp(effectiveChapters[index].startNs)).join(" · ")}
                onClick={() => {
                  handleModeChange("chapters");
                  setChapterStart(null);
                  applyCuts(guideCuts);
                }}>
                {guideCutsApplied ? tr("已采用切点") : tr("建议每 {0} 章一集", guideCuts[0])}
              </button>
            )}
            {!guideCuts && !guideCountMismatch &&
              <span className="mkv-split-warn">{tr("章点无法可靠对应分集，请手动设置切点。")}</span>}
          </>}
          {guideCountMismatch && <span className="mkv-split-warn">
            {tr("盘表 {0} 章，时间轴 {1} 章，无法逐章对应。", guide.chapterNames.length, scan.chapters.length)}
          </span>}
        </div>
      )}

      {!manual && mode === "chapters" && (
        <div className="mkv-split-chapter-controls">
          {scan === null ? (
            <p className="mkv-split-empty-note">
              {tr("先读取时间轴。")}
            </p>
          ) : (
            <>
              {recommendation !== null && (
                <button
                  type="button"
                  className="mkv-split-reco"
                  onClick={() => applyChaptersPerEpisode(recommendation.chaptersPerEpisode)}
                  disabled={actionDisabled || recommendedCutsApplied}
                >
                  <span>{recommendation.label}</span>
                  <span>{recommendedCutsApplied ? tr("已采用") : tr("套用")}</span>
                </button>
              )}

              <div className="mkv-split-presets" role="group" aria-label={tr("章节切分快捷预设")}>
                <button type="button" className="btn small ghost mkv-split-each" aria-pressed={perChapter}
                  onClick={() => applyChaptersPerEpisode(1)} disabled={actionDisabled || effectiveChapterCount < 2}
                  title={tr("逐章生成编号文件，不改变原 MKV")}>{tr("每章一个文件")}</button>
                <div role="group" aria-label={tr("每集章数")}>
                  {tr("每集")}
                  {[4, 5, 6].map((n) => (
                    <button key={n} type="button" className="btn small ghost" aria-label={tr("每 {0} 章一集", n)}
                      onClick={() => applyChaptersPerEpisode(n)} disabled={actionDisabled || effectiveChapterCount <= n}>
                      {tr("{0} 章", n)}
                    </button>
                  ))}
                </div>
                <div role="group" aria-label={tr("均分集数")}>
                  {tr("均分")}
                  {[2, 3, 4].map((n) => (
                    <button key={n} type="button" className="btn small ghost" aria-label={tr("均分 {0} 集", n)}
                      onClick={() => applyEpisodeCount(n)} disabled={actionDisabled || effectiveChapterCount < n}>
                      {tr("{0} 集", n)}
                    </button>
                  ))}
                </div>
                <form
                  className="mkv-split-custom"
                  onSubmit={(event) => {
                    event.preventDefault();
                    applyCustomChapters();
                  }}
                >
                  <label htmlFor={customChaptersId}>{tr("每")}</label>
                  <input
                    id={customChaptersId}
                    type="number"
                    min={1}
                    max={Math.max(1, effectiveChapterCount)}
                    value={customChapters}
                    onChange={(event) => setCustomChapters(event.target.value)}
                    disabled={actionDisabled}
                    aria-label={tr("每多少章一个文件")}
                  />
                  <span>{tr("章")}</span>
                  <button type="submit" className="btn small ghost" disabled={actionDisabled}>
                    {tr("应用")}
                  </button>
                </form>
                <button
                  type="button"
                  className="btn small ghost mkv-split-clear"
                  onClick={() => applyCuts([])}
                  disabled={actionDisabled || chapterCuts.length === 0}
                >
                  {tr("清除切点")}
                </button>
              </div>

              {chapterHint !== null && <p className="mkv-split-hint is-warn">{chapterHint}</p>}

              <details className="mkv-split-chapters">
                <summary>
                  {tr("调整切点")}
                  <span className="mkv-split-chapters-count mono">
                    {tr("{0} 个切点 / {1} 章", chapterCuts.length, effectiveChapterCount)}
                  </span>
                </summary>
                <div className="mkv-split-chapter-strip">
                  {effectiveChapters.map((chapter, index) => {
                    const cutIndex = index + 1;
                    const isCut = chapterCutSet.has(cutIndex) && cutIndex < effectiveChapterCount;
                    return (
                      <div className="mkv-split-chapter-unit" key={`${chapter.index}-${chapter.startNs}`}>
                        <span
                          className="mkv-split-chapter-chip"
                          title={[tr("第 {0} 章 · {1} 起", index + 1, formatSplitTimestamp(chapter.startNs)),
                            embedded && scan.embeddedNames?.[index]?.trim()].filter(Boolean).join(" · ")}
                        >
                          <strong>#{index + 1}</strong>
                          <span className="mono">{formatSplitDuration(chapter.startNs)}</span>
                        </span>
                        {cutIndex < effectiveChapterCount && (
                          <button
                            type="button"
                            className={`mkv-split-cut${isCut ? " is-on" : ""}`}
                            aria-pressed={isCut}
                            aria-label={tr("在第 {0} 章与第 {1} 章之间切分", cutIndex, cutIndex + 1)}
                            title={
                              isCut
                                ? tr("取消第 {0} 章前的切点", cutIndex + 1)
                                : tr("在第 {0} 章前切分", cutIndex + 1)
                            }
                            onClick={() => toggleChapterCut(cutIndex)}
                            disabled={actionDisabled}
                          >
                            ✂
                          </button>
                        )}
                      </div>
                    );
                  })}
                </div>
                <p className="mkv-split-note">
                  {tr("点击 ✂ 设置或取消切点。")}
                </p>
              </details>
            </>
          )}
        </div>
      )}

      {/* ─── 命名 / 输出目录 ─────────────────────────────────────────────── */}
      <div className="mkv-split-config">
        <div className="mkv-split-field">
          <label htmlFor={namingPresetId}>{tr("命名模板")}</label>
          <select
            id={namingPresetId}
            value={namingPreset}
            onChange={(event) => {
              setChapterStart(null);
              setNamingPreset(event.target.value as MkvSplitNamingPreset);
              setSplitResult(null);
            }}
            disabled={actionDisabled}
          >
            {MKV_SPLIT_NAMING_PRESETS.map((preset) => (
              <option key={preset} value={preset}>
                {formatSplitFileName(preset, tr("原名"), startEpisode, 2, season)}
              </option>
            ))}
          </select>
        </div>
        <div className="mkv-split-field is-narrow">
          <label htmlFor={startEpisodeId}>{plainNumbers ? tr("起始编号") : tr("起始集号")}</label>
          <div className="mkv-split-prefixed-input">
            <span aria-hidden="true">#</span>
            <input
              id={startEpisodeId}
              type="number"
              min={1}
              step={1}
              value={startEpisode}
              onChange={(event) => {
                const parsed = Number.parseInt(event.target.value, 10);
                const next = Number.isFinite(parsed) ? Math.max(1, parsed) : 1;
                if (chapterStart === null) setEpisodeStart(next);
                else setChapterStart(next);
                setSplitResult(null);
              }}
              disabled={actionDisabled}
            />
          </div>
        </div>
        {namingPreset === "stem_s01e" && (
          <label className="mkv-split-field is-narrow">
            {tr("季号")}
            <input type="number" min={0} max={9999} value={season} disabled={actionDisabled}
              onChange={(e) => {
                setNumberedTitles(undefined);
                setSeason(Math.min(9999, Math.max(0, Math.trunc(Number(e.target.value)))));
                setSplitResult(null);
              }} />
          </label>
        )}
        <div className="mkv-split-field is-naming-tools">
          <span className="mkv-split-field-label">{plainNumbers ? tr("标题") : tr("各集标题")}</span>
          <div className="mkv-split-naming-tools-row">
            {perChapter && scan && (
              <ChapterNamesButton scan={scan} mkvPath={sourceMkv} segments={segments} patches={segmentOps}
                guideNames={guide?.chapterNames ?? []}
                disabled={actionDisabled || scanBusy || !!scanError} apply={(changes) => {
                  setSegmentOps((previous) => ({ ...previous, ...changes }));
                  setSplitResult(null);
                  setSplitError(null);
                  setTitleBatchHint(null);
                }} />
            )}
            <button
              type="button"
              className="btn small ghost"
              aria-expanded={titleBatchOpen}
              onClick={() => {
                setTitleBatchOpen((open) => !open);
                setTitleBatchHint(null);
                setOnlineOpen(false);
              }}
              disabled={actionDisabled}
              title={tr("逐行填入输出标题")}
            >
              {tr("批量粘贴标题")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              aria-expanded={onlineOpen}
              onClick={() => {
                setTitleBatchOpen(false);
                setTitleBatchHint(null);
                setOnlineOpen((open) => !open);
              }}
              disabled={actionDisabled}
              title={tr("搜索并填入各集标题")}
            >
              {tr("从 Bangumi / TMDB 获取")}
            </button>
            {hasTitleOrCustomNames && (
              <button
                type="button"
                className="btn small ghost"
                onClick={handleResetCustomNames}
                disabled={actionDisabled}
                title={tr("清除标题与自定义文件名")}
              >
                {tr("清空标题/恢复默认")}
              </button>
            )}
          </div>
        </div>
        <div className="mkv-split-field is-grow">
          <label htmlFor={outputDirId}>{tr("输出目录")}</label>
          <div className="mkv-split-path-row">
            <input
              id={outputDirId}
              type="text"
              value={outputDir}
              placeholder={tr("输出目录（如 D:\\Rips）")}
              spellCheck={false}
              onChange={(event) => setOutputDir(event.target.value)}
              disabled={actionDisabled}
            />
            <button
              type="button"
              className="btn small ghost"
              onClick={() => void handlePickOutputDir()}
              disabled={actionDisabled}
            >
              {tr("浏览…")}
            </button>
          </div>
        </div>
        <label className="mkv-split-check" htmlFor={overwriteId}>
          <input
            id={overwriteId}
            type="checkbox"
            checked={overwrite}
            onChange={(event) => setOverwrite(event.target.checked)}
            disabled={actionDisabled}
          />
          <span>{tr("允许覆盖已有文件")}</span>
        </label>
      </div>

      {showTrueHd && (
        <div className="mkv-split-truehd">
          <label className="mkv-split-check">
            <input type="checkbox" checked={trueHdPreroll} aria-describedby={idBase + "-truehd"}
              disabled={manualDisabled}
              onChange={(event) => {
                setTrueHdPreroll(event.target.checked);
                setSplitResult(null);
                setSplitError(null);
              }} />
            <span>{tr("保留 TrueHD 起音")}</span>
          </label>
          <span className="mkv-split-note" id={idBase + "-truehd"}>
            {trueHdUnknown && <>{tr("仅在目标 MKV 含 TrueHD 音轨时生效。")} </>}
            {trueHdPreroll
              ? tr("预读前一个同步点，保留原有 Atmos 数据。mpv 可直接打开 MKV，VLC 请用播放列表。其他播放器可能播出前段尾音。")
              : tr("按原轨拆分，不重复音频包。单独播放时可能听不到开头的声音。")}
          </span>
        </div>
      )}

      {titleBatchOpen && (
        <div className="mkv-split-batch" role="region" aria-label={tr("批量粘贴标题")}>
          <div className="mkv-split-batch-head">
            <strong>{tr("批量粘贴标题")}</strong>
            <span className="mkv-split-note">{tr("每行一个标题，空行跳过。")}</span>
          </div>
          <textarea
            className="mkv-split-batch-input"
            value={titleBatchText}
            rows={5}
            spellCheck={false}
            autoFocus
            placeholder={
              tr("第1話 冒険の終わり\n第2話 別に魔法じゃなくたって…\n第3話 人を殺す魔法")
            }
            aria-label={tr("批量粘贴标题（每行一个标题）")}
            onChange={(event) => {
              setTitleBatchText(event.target.value);
              setTitleBatchHint(null);
            }}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.stopPropagation();
                setTitleBatchOpen(false);
                setTitleBatchHint(null);
              }
            }}
          />
          <div className="mkv-split-batch-foot">
            <span className="mkv-split-batch-count">
              {tr("将填入 {0} 个标题", Math.min(titleBatchTitles.length, outputs.length))}
            </span>
            <button
              type="button"
              className="btn small"
              onClick={handleApplyEpisodeTitles}
              disabled={
                actionDisabled || outputs.length === 0 || titleBatchTitles.length === 0
              }
            >
              {tr("套用到输出标题")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              onClick={() => {
                setTitleBatchOpen(false);
                setTitleBatchHint(null);
              }}
            >
              {tr("取消")}
            </button>
          </div>
          {titleBatchHint !== null && (
            <p className="mkv-split-hint is-warn">{titleBatchHint}</p>
          )}
        </div>
      )}

      {onlineOpen && (
        <div
          className="mkv-split-online"
          role="region"
          aria-label={tr("从 Bangumi / TMDB 获取各集标题")}
        >
          <div className="mkv-split-online-head">
            <div className="mkv-split-online-title">
              <strong>{tr("匹配分集标题")}</strong>
            </div>
            <button
              type="button"
              className="icon-close"
              onClick={() => setOnlineOpen(false)}
              aria-label={tr("收起")}
              title={tr("收起在线标题 (Esc)")}
            >
              ×
            </button>
          </div>

          <EpisodeLookup key={season} keyword={keywordPrefill?.trim() || sourceStem} disabled={actionDisabled}
            preferredSeason={season} initial={matchedCatalog} options={(catalog) => (
              <>
                {catalog.source === "Bangumi" && (
                  <select aria-label={tr("Bangumi 标题语言")} value={bgmOnlineLang} disabled={actionDisabled}
                    onChange={(e) => setBgmOnlineLang(e.target.value as OnlineEpisodeTitleLang)}>
                    {BGM_ONLINE_LANG_OPTIONS.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
                  </select>
                )}
                <select aria-label={tr("标题匹配方式")} value={onlineMatchMode} disabled={actionDisabled}
                  onChange={(e) => setOnlineMatchMode(e.target.value as OnlineEpisodeMatchMode)}>
                  <option value="by_number">{tr("按集号匹配")}</option>
                  <option value="sequential">{tr("按顺序填入")}</option>
                </select>
              </>
            )}>
            {(catalog) => renderOnlineMatch(matchOnlineEpisodeTitles(outputs, catalog.episodes, {
              matchMode: onlineMatchMode,
              lang: catalog.source === "TMDB" ? "orig" : bgmOnlineLang,
            }), catalog)}
          </EpisodeLookup>
        </div>
      )}

      {firstGeneratedName !== "" && (
        <p className="mkv-split-name-preview">
          {tr("首个输出：")}<span className="mono">{firstGeneratedName}</span>
          {boundMkvName !== "" && (
            <span className="mkv-split-note"> {tr("· 解析自 {0}", boundMkvName)}</span>
          )}
        </p>
      )}

      {/* ─── 输出计划表 ─────────────────────────────────────────────────── */}
      <div className="mkv-split-table-shell">
        <div className="mkv-split-table-head">
          <strong>{tr("输出计划")}</strong>
          <span className="mkv-split-note">{tr("视频按关键帧拆分，实际切点可能延后。")}</span>
          {(showFlac || showSubtitles) && <span className="mkv-split-note">
            {showFlac && tr("仅内嵌 FLAC 按实际视频切点无损重编码，其他音视频轨道直接复用。")}{" "}
            {showSubtitles && tr("跨集字幕按切点裁剪，在下一集接续。")}
          </span>}
        </div>
        {segments.length === 0 ? (
          <p className="mkv-split-empty-note">
            {tr("读取时间轴后生成输出计划。")}
          </p>
        ) : (
          <div className="mkv-split-table-wrap">
            <table className="mkv-split-table">
              <thead>
                <tr>
                  <th scope="col">{tr("保留")}</th>
                  <th scope="col">{plainNumbers ? tr("编号") : tr("序号 / 集号")}</th>
                  <th scope="col">{tr("时间区间")}</th>
                  <th scope="col">{tr("时长")}</th>
                  <th scope="col">{tr("来源")}</th>
                  <th scope="col">{tr("标题 / 输出文件名")}</th>
                  {showMerge && <th scope="col">{tr("合并")}</th>}
                </tr>
              </thead>
              <tbody>
                {segments.map((segment, index) => {
                  const mapped = segmentOutputMap.get(segment.id);
                  const isLeader = mapped?.leader ?? false;
                  const showFullName =
                    fullNameEditors[segment.id] ??
                    (segment.customFileName ?? "").trim() !== "";
                  const hasPreviousIncluded = firstIncluded >= 0 && index > firstIncluded;
                  const rangeEnd = segment.endNs === null ? tr("片尾") : rangeTime(segment.endNs);
                  const merged = hasPreviousIncluded && segment.mergeWithPrev;
                  const rangeTitle = `${rangeDetail(segment.startNs)} → ${
                    segment.endNs === null ? "EOF" : rangeDetail(segment.endNs)
                  }`;
                  return (
                    <tr
                      key={segment.id}
                      className={segment.included ? undefined : "is-skipped"}
                      data-segment-state={
                        !segment.included && segment.autoSkippedReason !== null
                          ? "auto-skipped"
                          : undefined
                      }
                    >
                      <td className="mkv-split-cell-check">
                        <input
                          type="checkbox"
                          checked={segment.included}
                          aria-label={`${segment.included ? tr("跳过") : tr("保留")} ${segment.sourceLabel}`}
                          onChange={() => {
                            const nextIncluded = !segment.included;
                            patchSegment(segment.id, {
                              included: nextIncluded,
                              ...(nextIncluded ? {} : { mergeWithPrev: false }),
                            });
                          }}
                          disabled={actionDisabled}
                        />
                      </td>
                      <td className="mkv-split-cell-index">
                        {!plainNumbers && (
                          <span className="mkv-split-row-index mono">
                            #{String(index + 1).padStart(2, "0")}
                          </span>
                        )}
                        <span className="mkv-split-episode mono">
                          {mapped === undefined
                            ? "—"
                            : `${outputNumber(mapped.output.episodeNumber)}${isLeader ? "" : " +"}`}
                        </span>
                      </td>
                      <td className="mkv-split-cell-time mono" title={rangeTitle}>
                        <span>{rangeTime(segment.startNs)}</span>{" → "}
                        <span>{rangeEnd}</span>
                      </td>
                      <td className="mkv-split-cell-duration mono">
                        {formatSplitDuration(segment.durationNs)}
                      </td>
                      <td className="mkv-split-cell-source">
                        <span className="mkv-split-source-label">
                          {segment.sourceLabel}
                          {mode === "playitems" && segment.chapterCount > 0 && (
                            <span className="mkv-split-source-count">
                              {tr(" · {0} 章", segment.chapterCount)}
                            </span>
                          )}
                        </span>
                        {segment.autoSkippedReason !== null && (
                          <span className="mkv-split-skip-reason" title={tr(SHORT_PLAYITEM_SKIP_HINT)}>
                            {tr(SHORT_PLAYITEM_SKIP_HINT)}
                          </span>
                        )}
                      </td>
                      <td className="mkv-split-cell-name">
                        {!segment.included ? (
                          <span className="mkv-split-name-muted">{tr("已跳过（不导出）")}</span>
                        ) : !isLeader || mapped === undefined ? (
                          <span className="mkv-split-name-muted">
                            {tr("并入上一个文件，沿用其名称")}
                          </span>
                        ) : (
                          <div className="mkv-split-title-cell">
                            <input
                              ref={(element) => {
                                if (element === null) {
                                  episodeTitleInputRefs.current.delete(
                                    mapped.output.episodeIndex,
                                  );
                                } else {
                                  episodeTitleInputRefs.current.set(
                                    mapped.output.episodeIndex,
                                    element,
                                  );
                                }
                              }}
                              type="text"
                              className="mkv-split-title-input"
                              value={segment.episodeTitle ?? ""}
                              placeholder={tr("输入标题（可选）")}
                              maxLength={160}
                              spellCheck={false}
                              onChange={(event) => {
                                const next = event.target.value;
                                patchSegment(segment.id, {
                                  episodeTitle: next.trim() === "" ? null : next,
                                  customFileName: null,
                                });
                              }}
                              onKeyDown={(event) => {
                                if (event.nativeEvent.isComposing || event.key !== "Enter") return;
                                event.preventDefault();
                                focusNextEpisodeTitle(mapped.output.episodeIndex);
                              }}
                              disabled={actionDisabled}
                              aria-label={`${segment.sourceLabel} ${plainNumbers ? tr("标题") : tr("分集标题")}`}
                              title={tr("按 Enter 跳到下一项。更改模板或起始编号会更新文件名。")}
                            />
                            <div className="mkv-split-output-line">
                              <span
                                className="mkv-split-output-name mono"
                                title={mapped.output.fileName}
                              >
                                {mapped.output.fileName}
                              </span>
                              <button
                                type="button"
                                className={`mkv-split-name-toggle${showFullName ? " is-on" : ""}`}
                                aria-expanded={showFullName}
                                onClick={() => toggleFullNameEditor(segment.id, showFullName)}
                                disabled={actionDisabled}
                                title={tr("编辑完整文件名；清空即恢复自动命名")}
                              >
                                {showFullName ? tr("收起文件名") : tr("改文件名")}
                              </button>
                            </div>
                            {showFullName && (
                              <input
                                ref={(element) => {
                                  if (element === null) {
                                    leaderInputRefs.current.delete(
                                      mapped.output.episodeIndex,
                                    );
                                  } else {
                                    leaderInputRefs.current.set(
                                      mapped.output.episodeIndex,
                                      element,
                                    );
                                  }
                                }}
                                type="text"
                                className="mkv-split-name-input"
                                value={segment.customFileName ?? ""}
                                placeholder={mapped.output.fileName}
                                maxLength={180}
                                spellCheck={false}
                                onChange={(event) =>
                                  patchSegment(segment.id, {
                                    customFileName:
                                      event.target.value.trim() === ""
                                        ? null
                                        : event.target.value,
                                  })
                                }
                                onKeyDown={(event) => {
                                  if (event.nativeEvent.isComposing || event.key !== "Enter") return;
                                  event.preventDefault();
                                  focusNextEpisodeFileName(mapped.output.episodeIndex);
                                }}
                                disabled={actionDisabled}
                                aria-label={tr("{0} 完整输出文件名", segment.sourceLabel)}
                                title={tr("按 Enter 跳到下一项。留空使用模板和标题。")}
                              />
                            )}
                          </div>
                        )}
                      </td>
                      {showMerge && (
                        <td className="mkv-split-cell-merge">
                          {hasPreviousIncluded && segment.included && (
                            <button type="button" className="btn small ghost mkv-split-merge"
                              aria-pressed={merged} disabled={actionDisabled}
                              aria-label={segment.sourceLabel + tr(" 并入上段")}
                              onClick={() => patchSegment(segment.id, { mergeWithPrev: !merged })}>
                              {merged ? tr("取消合并") : tr("并入上段")}
                            </button>
                          )}
                        </td>
                      )}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>

      {/* ─── 失败 / 成功结果 ─────────────────────────────────────────────── */}
      {splitError !== null &&
        renderRawError(
          tr("MKV 无损分割失败"),
          splitError,
          describeMkvSplitError(splitError, isWebUi),
        )}
      {helperFailed && mkvmergeReady && missingHelpers && !toolStatusError && !isWebUi &&
        <MkvToolSetup purpose="split" disabled={actionDisabled} />}

      {splitResult !== null && (
        <section className="mkv-split-result" aria-live="polite">
          <header className="mkv-split-result-head">
            <div className="mkv-split-result-title">
              <span className="mkv-split-result-mark" aria-hidden="true">
                ✓
              </span>
              <div>
                <strong>{tr("已导出 {0} 个无损 MKV", splitResult.outputs.length)}</strong>
                {rebuiltTracks && <span className="mkv-split-note">{rebuiltTracks}</span>}
                <span className="mkv-split-result-sub">
                  {tr("耗时 {0} · {1}", formatElapsed(splitResult.elapsedMs), splitResult.outputDir)}
                </span>
                <TaskDetails message={splitResult.message} />
              </div>
            </div>
            {canOpenOutputDir && (
              <button
                type="button"
                className="btn small"
                onClick={() => void handleOpenOutputDir()}
                disabled={openDirBusy}
              >
                {openDirBusy ? tr("打开中…") : tr("打开输出目录")}
              </button>
            )}
          </header>
          {!canOpenOutputDir && (
            <div className="capability-note">{tr("打开本地目录仅桌面端可用；文件已保存在服务器输出目录。")}</div>
          )}

          {openDirError !== null &&
            renderRawError(tr("打开输出目录失败"), openDirError, null)}

          {!splitResult.vlcPlaylistPath &&
            splitResult.warnings.some((warning) => warning.startsWith("[MKV_SPLIT_VLC_PLAYLIST]")) && (
              <div className="capability-note is-warn" role="status">
                {tr("MKV 已保存，VLC 播放列表写入失败。可用 mpv 直接播放。")}
                {isWebUi && <> {tr("使用 VLC 时，可下载下方单个文件的 .m3u。")}</>}
              </div>
            )}

          {splitResult.vlcPlaylistPath && (
            <div className="mkv-split-result-item mkv-split-vlc">
              <div className="mkv-split-result-file">
                <strong>{tr("VLC 播放列表")}</strong>
                <span className="mkv-split-note">
                  {isWebUi
                    ? tr("本机播放请下载下方单个文件的 .m3u，整组播放列表与 MKV 一起保存在服务器上。")
                    : tr("用 VLC 打开此列表可跳过预读音频。移动文件时，请把列表和 MKV 放在同一目录。")}
                </span>
                <span className="mkv-split-result-path mono" title={splitResult.vlcPlaylistPath}>
                  {splitResult.vlcPlaylistPath}
                </span>
              </div>
              <MakemkvCopyButton text={splitResult.vlcPlaylistPath} label={tr("VLC 播放列表路径")} />
            </div>
          )}
          <ul className="mkv-split-result-list">
            {splitResult.outputs.map((output) => (
              <li key={`${output.index}-${output.path}`} className="mkv-split-result-item">
                <span className="mkv-split-result-index mono">
                  #{String(output.index + 1).padStart(2, "0")}
                </span>
                <div className="mkv-split-result-file">
                  <strong>{output.fileName}</strong>
                  <span className="mkv-split-result-meta mono">
                    {tr("{0} · {1} · 计划 {2} → {3}",
                      formatBytes(output.sizeBytes),
                      outputDurationLabel(output),
                      rangeTime(output.startNs),
                      output.endNs === null ? tr("片尾") : rangeTime(output.endNs),
                    )}
                    {output.trueHdLeadNs != null && output.trueHdLeadNs > 0 &&
                      tr(" · TrueHD 预读 {0} ms", output.trueHdLeadNs / 1e6)}
                  </span>
                  <span className="mkv-split-result-path mono" title={output.path}>
                    {output.path}
                  </span>
                </div>
                <MakemkvCopyButton text={output.path} label={tr("输出文件路径")} />
                <ExternalPlayActions path={output.path} compact />
              </li>
            ))}
          </ul>

          {splitResult.outputs.length > 0 && (
            <SplitEpisodeMetadata key={splitResult.jobId} jobId={isWebUi ? splitResult.jobId : undefined}
              keyword={keywordPrefill?.trim() || sourceStem}
              disabled={actionDisabled} files={splitEpisodeTargets(splitResult.outputs)}
              start={startEpisode} season={season} initial={matchedCatalog} />
          )}

          {splitResult.warnings.length > 0 && (
            <details className="mkv-split-warnings">
              <summary>{tr("拆分警告（{0}）", splitResult.warnings.length)}</summary>
              <div className="mkv-split-warn-copy">
                <MakemkvCopyButton
                  text={splitResult.warnings.join("\n")}
                  label={tr("拆分警告")}
                />
              </div>
              <ul>
                {splitResult.warnings.map((warning, index) => (
                  <li key={`${index}-${warning}`}>{warning}</li>
                ))}
              </ul>
            </details>
          )}

          <details className="mkv-split-diagnostics">
            <summary>{tr("mkvmerge 规格与工具")}</summary>
            <div className="mkv-split-diag-row">
              <span>parts</span>
              <span className="mono">{splitResult.partsSpec || "—"}</span>
              <MakemkvCopyButton text={splitResult.partsSpec} label={tr("parts 规格")} />
            </div>
            <div className="mkv-split-diag-row">
              <span>mkvmerge</span>
              <span className="mono">{splitResult.toolPath}</span>
              <span className="mkv-split-note">{mkvToolSourceLabel(splitResult.toolSource)}</span>
            </div>
          </details>
        </section>
      )}

      {cancelNotice !== null && (
        <div className="mkv-split-notice is-warn" role="status">
          {cancelNotice}
        </div>
      )}

      {(splitResult === null || outputDir.trim() !== splitResult.outputDir.trim()) && (
        <footer className="mkv-split-apply">
          <div className="mkv-split-apply-main">
            <div className="mkv-split-apply-info">
              {setupHint ? <span className="muted">{setupHint}</span> : (
                <>
                  <strong className="mkv-split-apply-count">{tr("将导出 {0} 个文件", outputs.length)}</strong>
                  <span className="muted">{tr("预计总时长 {0}", formatSplitClock(totalOutputDurationNs))}</span>
                  {validation.errors.map((error) => (
                    <span key={error} className="mkv-split-validation is-error">{error}</span>
                  ))}
                  {validation.warnings.map((warning) => (
                    <span key={warning} className="mkv-split-validation is-warn">{warning}</span>
                  ))}
                </>
              )}
              {progressListenError !== null && (
                <span
                  className="mkv-split-validation is-warn"
                  title={progressListenError}
                >
                  {tr("进度监听失败")}
                </span>
              )}
            </div>
            <div className="mkv-split-apply-actions">
              <button
                type="button"
                className="btn primary mkv-split-export"
                onClick={() => void handleSplit()}
                disabled={!canSplit || busy}
                title={splitBlockReason ?? (manual ? tr("按手动切点分割 MKV") : embedded ? tr("按内嵌章节分割 MKV") : tr("按 MPLS 无损导出"))}
              >
                {splitActive ? tr("正在无损分割…") : tr("无损分割导出")}
              </button>
            </div>
          </div>

          {splitActive && (
            <div className="mkv-split-progress" aria-live="polite">
              <div className="mkv-split-progress-head">
                <span className="mkv-split-progress-copy">
                  <span className="mkv-split-spinner" aria-hidden="true" />
                  <span>{progress === null
                    ? tr("正在准备无损分割计划…")
                    : PROGRESS_PHASE_LABELS[progress.phase] ?? tr("正在分割…")}</span>
                </span>
                <span className="mkv-split-progress-right">
                  <span className="mkv-split-progress-percent mono">{progressPercent}%</span>
                  <button
                    type="button"
                    className="btn small danger"
                    onClick={() => void handleCancelSplit()}
                    disabled={!can("chapter_mkv_split_cancel") || cancelBusy || cancelRequested}
                  >
                    {cancelRequested ? tr("正在取消…") : cancelBusy ? tr("请求中…") : tr("取消分割")}
                  </button>
                </span>
              </div>
              <div
                className="mkv-split-progress-track"
                role="progressbar"
                aria-label={tr("MKV 分割进度")}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={progressPercent}
              >
                <span
                  className="mkv-split-progress-fill"
                  style={{ width: `${progressPercent}%` }}
                />
              </div>
              <TaskDetails message={progress?.message} />
            </div>
          )}
        </footer>
      )}
    </section>
  );
}
