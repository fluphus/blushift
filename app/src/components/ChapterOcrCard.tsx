import { tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import {
  CHAPTER_MENU_ORDERS,
  CHAPTER_NAME_MAX_LENGTH,
  CHAPTER_OCR_ENGINES,
  CHAPTER_OCR_LANGUAGES,
  chapterOcrLanguageLabel,
  CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT,
  DEFAULT_CHAPTER_OCR_ENGINE,
  DEFAULT_CHAPTER_OCR_LANGUAGE,
  applyBatchPasteNames,
  buildChapterApplyPayload,
  buildChapterOcrRows,
  buildManualChapterRows,
  chapterErrorCode,
  chapterGuideForTarget,
  chapterOcrEngineResultDetail,
  chapterOcrSuggestionLabel,
  chapterOcrTargetTitles,
  chapterTitleMplsLabel,
  chapterTitleOptionLabel,
  describeChapterOcrError,
  describeChapterScanError,
  describeChapterOcrLanguageUsage,
  describeChapterOcrTargetsUnavailable,
  describePaddleBytes,
  describePaddleInstallResult,
  editedChapterRowCount,
  fillChapterGuideNames,
  fillEmptyAndPlaceholderDefaults,
  formatChapterTimestamp,
  hasFixedChapterCandidate,
  isChapterScanFor,
  sameChapterTimeline,
  isChapterOcrEngine,
  isChapterOcrLanguage,
  chapterWarnings,
  isPlaceholderChapterName,
  menuSequenceSize,
  orderedOcrCandidates,
  paddleDownloadButtonLabel,
  paddleOcrSourceLabel,
  planChapterOcrEngine,
  looksLikeEpisodeMenu,
  menuLineName,
  suggestChapterOcrTarget,
  summarizePaddleOcrStatus,
  validateChapterRows,
} from "../lib/chapterOcr";
import type { ChapterOcrRow, ChapterOcrTitleBinding } from "../lib/chapterOcr";
import { useChapterFileActivity, usePublishChapterDraft } from "./ChapterDraftScope";
import { useChapterPreviewWindow } from "./ChapterPreviewWindow";
import { ChapterAiSettings } from "./ChapterAiSettings";
import {
  aiOcrResult, aiReady, aiTarget, readAiChoice, rememberAiChoice, rememberKeyReference, withoutSavedKey, type AiChoice,
} from "../lib/chapterAi";
import { ChapterNameTable } from "./ChapterNameTable";
import { ChapterTimelineSource, useChapterTimelineSource } from "./ChapterTimelineSource";
import { useChapterEdits } from "../hooks/useChapterEdits";
import { MkvToolSetup, useMkvTools, refreshToolStatus } from "./MkvToolSetup";
import { mkvToolSourceLabel } from "../lib/mkvTools";
import { formatBytes } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  chapterAiForgetKey,
  chapterAiOcr,
  chapterAiSaveKey,
  chapterApply,
  chapterCaptureMenu,
  chapterOcr,
  chapterOcrCancelInstall,
  chapterOcrEngineStatus,
  chapterOcrInstallModels,
  chapterPreview,
  chapterScan,
  dialogPickFile,
  toErrorMessage,
} from "../lib/ipc";
import type {
  BdTitleDto,
  ChapterApplyDto,
  ChapterCaptureDto,
  ChapterMenuOrder,
  ChapterOcrDto,
  ChapterOcrEngine,
  ChapterPlaylistCandidateDto,
  ChapterScanDto,
  PaddleOcrStatusDto,
} from "../lib/types";
import { MakemkvCopyButton } from "./makemkv/MakemkvCopyButton";
import "./ChapterOcrCard.css";

/** OCR 语言记忆（只保存语言标签；不落盘任何截图/章节内容）。 */
const LANGUAGE_STORAGE_KEY = "blushift.chapterOcr.language";

/** Remember the chosen engine. Restoring a preference never triggers recognition. */
const ENGINE_STORAGE_KEY = "blushift.chapterOcr.engine";

const IS_TAURI_RUNTIME = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** 播放列表时长展示（去掉毫秒）：`1:36:12`。 */
function formatPlaylistClock(ns: number): string {
  return formatChapterTimestamp(ns).replace(/\.\d{3}$/u, "");
}

/** 直读 MPLS 候选下拉文案：`00001.mpls · 1:36:12 · 34 章`。 */
function directPlaylistOptionLabel(candidate: ChapterPlaylistCandidateDto): string {
  const fileName = candidate.fileName.trim() || `${candidate.playlistId}.mpls`;
  return tr("{0} · {1} · {2} 章", fileName, formatPlaylistClock(candidate.totalDurationNs), candidate.chapterCount);
}

function readStoredLanguage(): string {
  try {
    const raw = window.localStorage.getItem(LANGUAGE_STORAGE_KEY);
    if (raw !== null && isChapterOcrLanguage(raw)) return raw;
  } catch {
    // localStorage 不可用（隐私模式/配额）→ 用默认值，不影响主流程。
  }
  return DEFAULT_CHAPTER_OCR_LANGUAGE;
}

function writeStoredLanguage(language: string): void {
  try {
    window.localStorage.setItem(LANGUAGE_STORAGE_KEY, language);
  } catch {
    // 忽略：仅是偏好记忆。
  }
}

function readStoredEngine(): ChapterOcrEngine {
  try {
    const raw = window.localStorage.getItem(ENGINE_STORAGE_KEY);
    if (raw !== null && isChapterOcrEngine(raw)) return raw;
  } catch {
    // localStorage 不可用 → 默认 auto。
  }
  return DEFAULT_CHAPTER_OCR_ENGINE;
}

function previouslyChoseAi(): boolean {
  try {
    return window.localStorage.getItem(ENGINE_STORAGE_KEY) === "ai";
  } catch {
    return false;
  }
}

function writeStoredEngine(engine: ChapterOcrEngine | "ai"): void {
  try {
    window.localStorage.setItem(ENGINE_STORAGE_KEY, engine);
  } catch {
    // 忽略：仅是偏好记忆。
  }
}

/** 章节名 OCR 卡的状态（父级可据此显示「编辑中 / 已写入 N 章」徽标）。 */
export interface ChapterOcrCardStatus {
  state: "idle" | "editing" | "applied";
  activeCount?: number;
  appliedCount?: number;
}

export interface ChapterOcrCardProps {
  /** 该结果行绑定的 `.mkv` 产物完整路径（写入目标，每行独立）。 */
  mkvPath: string;
  /** 该行产物文件名（展示 + 目标标题默认匹配依据）。 */
  mkvFileName: string;
  /**
   * 允许在卡内选择目标 MKV（独立「为已有 MKV 命名章节」模式为 true；
   * 抓取结果行默认 false，路径由结果行绑定）。
   */
  allowPickTargetMkv?: boolean;
  onPickMkv?: (path: string) => void;
  /** `chapter_scan` 来源：盘符 / ISO 路径 / BDMV 目录 / 本机 MKV。 */
  source: string;
  /** 来源不可用原因（`null` = 可用；例如 `dev` 设备路径不支持章节扫描）。 */
  sourceReason: string | null;
  /** 同一盘符弹出光盘时也会改变的来源标识。 */
  sourceScope?: string;
  /** 结果行的已知标题与播放列表。仅独立工具省略此字段。 */
  resultTitle?: ChapterOcrTitleBinding | null;
  guideMatch?: import("../lib/types").DiscGuideMatch | null;
  /** 当前标题表（`null` = 尚未探测；用于目标标题下拉，不再要求唯一最长主轨）。 */
  titles: BdTitleDto[] | null;
  /** 当前勾选的标题：只作为下拉**默认建议**，不限制可选范围。 */
  selected: ReadonlySet<number>;
  /** 正常抓取/备份任务占用时禁用动作（卡片仍显示，不阻塞抓轨结果）。 */
  busy: boolean;
  /** 复用本页「播放原盘菜单」入口（可选；ISO/BDMV 同样适用）。 */
  onPlayMenu: (() => void) | null;
  /** 菜单播放启动中（禁用按钮）。 */
  menuPlayBusy: boolean;
  /** 应用内通知（可选；成功/失败都会同时在卡内展示）。 */
  onNotify: ((kind: "success" | "warn" | "error", title: string, message: string) => void) | null;
  /** 收起本行 OCR 卡（点击才展开；不影响抓取结果）。 */
  onClose: () => void;
  /**
   * 播放器当前是否正在运行（可选；`true` 时 Step 1 显示「✓ 菜单播放中」，
   * 不再诱惑用户重启正在播放的菜单会话）。
   */
  playerRunning?: boolean;
  /** 显式「重启菜单」回调（可选；省略时回退到 `onPlayMenu`）。 */
  onRestartMenu?: (() => void) | null;
  /** 状态变化回调（父级可显示「编辑中 / 已写入 N 章」徽标）。 */
  onStatusChange?: (status: ChapterOcrCardStatus) => void;
}

type ChapterOcrAction = "capture" | "scan" | "ocr" | "apply" | "pick-mkv";

interface ChapterTitleChoice {
  scope: string;
  titleId: number;
  sourceMpls: number;
  automatic: boolean;
}

/**
 * **MKV 抓取结果表内、按行展开**的章节名 OCR 卡。
 *
 * 流程（时间与名称严格分离；①播放菜单 → ②截取 → ③识别 → ④校对写入）：
 * 1. 用户在播放器打开光盘原盘菜单并进入章节页（复用本页「① 播放光盘菜单」）；
 * 2. 「② 截取当前菜单」→ `chapter_capture_menu`；
 * 3. 「③ 识别章节名」→ `chapter_scan`（所选目标标题的 MPLS 时间）+ `chapter_ocr`（名称候选）
 *    → 按章节数生成可编辑行；多页菜单按 `startNs` 追加合并，**保留已识别名称与手动修改**；
 * 4. 用户逐行校对/软排除后「④ 写入 MKV」→ `chapter_apply(本行 mkvPath, rows[].startNs + name)`。
 *
 * 可用的结果行标题带有明确绑定。无法确定产物归属或原选择失效时，由用户选定标题。
 * 也可直接编辑 MKV 自带的章节。时间戳只使用 `chapter_scan` 的 `startNs`。
 */
export function ChapterOcrCard({
  mkvPath,
  mkvFileName,
  allowPickTargetMkv = false,
  onPickMkv,
  source: inputSource,
  sourceReason: inputSourceReason,
  sourceScope: inputScope,
  resultTitle,
  guideMatch,
  titles,
  selected,
  busy,
  onPlayMenu,
  menuPlayBusy,
  onNotify,
  onClose,
  playerRunning = false,
  onRestartMenu = null,
  onStatusChange,
}: ChapterOcrCardProps) {
  const { features, isWebUi, can, loaded } = useHostCapabilities();
  const [busyKind, setBusyKind] = useState<ChapterOcrAction | null>(null);
  const [capture, setCapture] = useState<ChapterCaptureDto | null>(null);
  /** 无盘校对和浏览器端都可使用主机上的章节菜单截图缓存。 */
  const [manualCapturePath, setManualCapturePath] = useState("");
  const [cacheOpen, setCacheOpen] = useState(false);
  /** 最近一次已完成识别的截图路径（用于区分「待识别的新截图」与「已识别页」，保证单一主按钮焦点）。 */
  const [recognizedCapturePath, setRecognizedCapturePath] = useState<string | null>(null);
  const settingsPanelId = useId();
  const [scan, setScan] = useState<ChapterScanDto | null>(null);
  const [embeddedScanError, setEmbeddedScanError] = useState<string | null>(null);
  const [ocr, setOcr] = useState<ChapterOcrDto | null>(null);
  const beforePage = useRef<ChapterOcrRow[]>([]);
  const { rows, menuOrder, pageStart, loadRows, editRows, finishTyping, canUndo, canRedo, undo, redo } = useChapterEdits();
  const [heldPage, setHeldPage] = useState<{ scan: ChapterScanDto; ocr: ChapterOcrDto } | null>(null);
  const [language, setLanguage] = useState<string>(readStoredLanguage);
  const [engine, setEngine] = useState<ChapterOcrEngine>(readStoredEngine);
  const allowAi = isWebUi
    ? window.isSecureContext && can("chapter_ai_ocr") && can("chapter_ai_models") &&
      can("chapter_ai_save_key") && can("chapter_ai_forget_key")
    : IS_TAURI_RUNTIME;
  const [aiChoiceState, setAi] = useState<AiChoice | null>(() =>
    (isWebUi || IS_TAURI_RUNTIME) && previouslyChoseAi() ? readAiChoice() : null);
  const [keyBusy, setKeyBusy] = useState(false);
  const [keyError, setKeyError] = useState<string | null>(null);
  const ai = allowAi ? aiChoiceState : null;
  const target = ai && aiTarget(ai.provider);
  const aiMessage = ai && target && aiReady(ai)
    ? tr("仅向 {0} 发送本页菜单和章数，使用 {1}，可能计费。", target.host, ai.model.trim())
    : tr("请在 OCR 设置中选择模型并填写连接信息。");
  const [captureError, setCaptureError] = useState<string | null>(null);
  const [ocrError, setOcrError] = useState<string | null>(null);
  const [applyError, setApplyError] = useState<string | null>(null);
  const [applyResult, setApplyResult] = useState<ChapterApplyDto | null>(null);
  const [notice, setNotice] = useState<"choose" | "cleared" | { pasted: number } | null>(null);
  /** PaddleOCR 只读状态（打开卡查询一次；只读本地、不联网）。 */
  const [engineStatus, setEngineStatus] = useState<PaddleOcrStatusDto | null>(null);
  const [engineStatusBusy, setEngineStatusBusy] = useState(true);
  const [engineStatusError, setEngineStatusError] = useState<string | null>(null);
  /** 模型安装（**只有用户点击**「下载增强 OCR」才会调用后端）。 */
  const [installBusy, setInstallBusy] = useState(false);
  const [cancelInstallBusy, setCancelInstallBusy] = useState(false);
  const [installError, setInstallError] = useState<string | null>(null);
  const [installNotice, setInstallNotice] = useState<string | null>(null);
  /** `chapter_tool_status` 只读检测（提前告知 mkvpropedit 是否可用）。 */
  const { toolStatus, toolStatusBusy, toolStatusError } = useMkvTools();
  /** 菜单截图预览（后端 data URL；asset 协议未启用时的兜底提示见 `previewFailed`）。 */
  const [previewFailed, setPreviewFailed] = useState(false);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const [targetChoice, setTargetChoice] = useState<ChapterTitleChoice | null>(null);
  const [pickedMkvPath, setPickedMkvPath] = useState<string | null>(null);
  const [writingPaths, setWritingPaths] = useState<ReadonlySet<string>>(() => new Set());
  const [pickMkvError, setPickMkvError] = useState<string | null>(null);
  /** 未探测 MakeMKV 标题时，直读 BDMV/PLAYLIST/*.mpls 得到的候选播放列表。 */
  const [directCandidates, setDirectCandidates] = useState<ChapterPlaylistCandidateDto[]>([]);
  /** 直读模式下显式选中的播放列表。多候选不可默认使用最长项。 */
  const [directChoice, setDirectChoice] = useState<{ scope: string; playlistId: string } | null>(null);
  /** OCR 设置抽屉（默认关闭；Paddle 安装中/选择 Paddle 但模型缺失时自动打开）。 */
  const [settingsOpen, setSettingsOpen] = useState(() => !!ai && !aiReady(ai));
  /** 点击截图后的全屏核对浮层。 */
  const [zoomOpen, setZoomOpen] = useState(false);
  /** 批量粘贴抽屉。 */
  const [pasteOpen, setPasteOpen] = useState(false);
  const [pasteText, setPasteText] = useState("");
  /** 最近聚焦的章节输入框（点击 OCR 原始行时一键填入）。 */
  const [activeRowIndex, setActiveRowIndex] = useState<number | null>(null);
  const [rawLineHint, setRawLineHint] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const rowsRef = useRef<ChapterOcrRow[]>(rows);
  useLayoutEffect(() => { rowsRef.current = rows; }, [rows]);
  const rowInputRefs = useRef<Map<number, HTMLInputElement>>(new Map());
  const previewCaptureRef = useRef<ChapterCaptureDto | null>(null);
  const statusCallbackRef = useRef(onStatusChange);
  statusCallbackRef.current = onStatusChange;

  const pickedMkv = allowPickTargetMkv ? pickedMkvPath : null;
  const boundMkvPath = pickedMkv ?? mkvPath;
  const timeline = useChapterTimelineSource(boundMkvPath, inputSource, inputSourceReason, inputScope);
  const { source, sourceReason, sourceScope, embedded } = timeline;
  const menuAvailable = !embedded || (timeline.canChoose && onPlayMenu !== null);
  const canCapture = menuAvailable && features.menuCapture;
  const canBrowseCache = !isWebUi && features.nativeDialog;
  usePublishChapterDraft(boundMkvPath, heldPage || embeddedScanError ? null : scan, rows);
  const boundMkvFileName = pickedMkv === null ? mkvFileName : pickedMkv.split(/[\\/]/u).pop() ?? "";
  useLayoutEffect(() => { setPickedMkvPath(null); }, [allowPickTargetMkv, mkvPath]);

  const titleScope = JSON.stringify([
    embedded, source, sourceReason, sourceScope, mkvPath, boundMkvPath, resultTitle === undefined,
    embedded ? resultTitle?.titleId : null,
  ]);
  const candidates = useMemo(() => {
    if (embedded) return [];
    const eligible = chapterOcrTargetTitles(titles);
    return resultTitle == null ? eligible : eligible.filter((title) => title.id === resultTitle.titleId);
  }, [embedded, resultTitle, titles]);
  const activeChoice = targetChoice?.scope === titleScope ? targetChoice : null;
  const selectedDirectPlaylistId = directChoice?.scope === titleScope ? directChoice.playlistId : null;
  const directMode =
    !embedded && resultTitle === undefined && activeChoice === null && candidates.length === 0 &&
    sourceReason === null && source.trim() !== "";
  const suggestion = useMemo(
    () => suggestChapterOcrTarget({ titles, selected, mkvPath: boundMkvPath }),
    [boundMkvPath, titles, selected],
  );
  const automaticTitle = embedded ? null : resultTitle === undefined
    ? (suggestion.needsConfirm ? null : suggestion.title)
    : resultTitle === null
      ? null
      : candidates.find((title) => title.sourceMpls === resultTitle.sourceMpls) ?? null;
  const effectiveTitle = activeChoice === null
    ? automaticTitle
    : activeChoice.automatic && (
      automaticTitle?.id !== activeChoice.titleId || automaticTitle.sourceMpls !== activeChoice.sourceMpls
    )
      ? null
      : candidates.find((title) => title.id === activeChoice.titleId &&
        title.sourceMpls === activeChoice.sourceMpls) ?? null;
  // 锁定已匹配的 id 与 MPLS，探测列表变化时由用户重新选择。
  useLayoutEffect(() => {
    if (activeChoice !== null) return;
    setTargetChoice(automaticTitle?.sourceMpls != null
      ? { scope: titleScope, titleId: automaticTitle.id, sourceMpls: automaticTitle.sourceMpls, automatic: true }
      : null);
  }, [activeChoice, automaticTitle, titleScope]);

  const suggestionLabel = chapterOcrSuggestionLabel(suggestion.source);
  const targetsUnavailable = candidates.length > 0 ? null : resultTitle == null || titles === null
    ? describeChapterOcrTargetsUnavailable(titles)
    : tr("标题 #{0} 缺少可用于章节命名的播放列表，请确认原盘后重新读取标题。", resultTitle.titleId);
  const mplsId = directMode ? selectedDirectPlaylistId : effectiveTitle?.sourceMpls ?? null;
  const guideTitleId = embedded ? resultTitle && resultTitle.titleId : effectiveTitle?.id ?? null;
  const guide = chapterGuideForTarget(boundMkvPath === mkvPath ? guideMatch : null, guideTitleId);
  const guideFill = useMemo(() => scan && guide?.chapterNames?.length && rows.length
    ? fillChapterGuideNames(scan, rows, guide.chapterNames) : null, [guide, rows, scan]);
  const workScope = JSON.stringify([titleScope, directMode, effectiveTitle?.id, mplsId]);
  const detached = useChapterPreviewWindow(workScope, capture, previewUrl, isWebUi || !IS_TAURI_RUNTIME);
  const workScopeRef = useRef(workScope);
  const generationRef = useRef(0);
  const actionRef = useRef<ChapterOcrAction | null>(null);
  const scanSequenceRef = useRef(0);
  const lastEmbeddedRead = useRef<string | null>(null);
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      generationRef.current += 1;
    };
  }, []);

  const isCurrent = useCallback((generation: number) => (
    mountedRef.current && generationRef.current === generation
  ), []);
  const beginAction = useCallback((action: ChapterOcrAction): number | null => {
    if (busy || actionRef.current !== null || workScopeRef.current !== workScope) return null;
    actionRef.current = action;
    setBusyKind(action);
    return generationRef.current;
  }, [busy, workScope]);
  const finishAction = useCallback((generation: number): void => {
    if (!isCurrent(generation)) return;
    actionRef.current = null;
    setBusyKind(null);
  }, [isCurrent]);

  /* ── OCR 引擎：只读状态 + 选择走向 + 语言说明（纯函数派生，无副作用）──────── */
  const engineSummary = useMemo(() => summarizePaddleOcrStatus(engineStatus), [uiLanguage(), engineStatus]);
  const enginePlan = useMemo(
    () => planChapterOcrEngine(engine, engineStatus),
    [uiLanguage(), engine, engineStatus],
  );
  const languageUsage = useMemo(
    () => describeChapterOcrLanguageUsage(engine, engineStatus),
    [uiLanguage(), engine, engineStatus],
  );
  const windowsSupported = engineStatus?.windowsOcrSupported !== false;
  const needsModels = !ai && engineStatus !== null && !engineSummary.available &&
    (engine === "paddle" || !windowsSupported);
  const engineUnavailable = ai
    ? !aiReady(ai) || !previewUrl || previewFailed || previewLoading
    : (engine === "windows" && !windowsSupported) || needsModels;
  const windowsLanguageRelevant =
    !ai && windowsSupported && (engine === "windows" || (engine === "auto" && !engineSummary.available));
  const currentLanguage = CHAPTER_OCR_LANGUAGES.find((item) => item.value === language)?.label;
  const ocrLabel = ai ? "AI" : !engineStatus ? "" : needsModels ? tr("未就绪") : windowsLanguageRelevant ? currentLanguage : tr("多语种");
  const changeLanguage = (next: string) => {
    if (!isChapterOcrLanguage(next)) return;
    setLanguage(next);
    writeStoredLanguage(next);
    setOcrError(null);
  };

  /** 只读查询 Paddle 模型状态（不联网；打开卡自动调用一次，也可手动刷新）。 */
  const refreshEngineStatus = useCallback(async (): Promise<void> => {
    setEngineStatusBusy(true);
    setEngineStatusError(null);
    try {
      const dto = await chapterOcrEngineStatus();
      if (mountedRef.current) setEngineStatus(dto);
    } catch (error) {
      if (mountedRef.current) setEngineStatusError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setEngineStatusBusy(false);
    }
  }, []);

  useEffect(() => {
    void refreshEngineStatus();
  }, [refreshEngineStatus]);

  // 跨主机访问时，浏览器记住的 Windows 引擎可能不可用。不改写其它主机的偏好。
  useEffect(() => {
    if (!windowsSupported && engine === "windows") setEngine("auto");
    if (installBusy || (needsModels && (!embedded || capture !== null))) setSettingsOpen(true);
  }, [capture, embedded, engine, installBusy, needsModels, windowsSupported]);

  /** Esc 关闭截图浮层 / 批量粘贴抽屉（键盘可达性）。 */
  useEffect(() => {
    if (!zoomOpen && !pasteOpen) return () => undefined;
    const handleKeyDown = (event: KeyboardEvent): void => {
      if (event.key !== "Escape") return;
      setZoomOpen(false);
      setPasteOpen(false);
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [pasteOpen, zoomOpen]);

  /** 父级状态徽标：空闲 / 编辑中 / 已写入。 */
  useEffect(() => {
    const callback = statusCallbackRef.current;
    if (callback === undefined) return;
    if (applyResult !== null) {
      callback({
        state: "applied",
        activeCount: rows.filter((row) => !row.exclusion).length,
        appliedCount: applyResult.chaptersWritten,
      });
      return;
    }
    if (rows.length > 0) {
      callback({
        state: "editing",
        activeCount: rows.filter((row) => !row.exclusion).length,
      });
      return;
    }
    callback({ state: "idle" });
  }, [applyResult, rows]);

  /** 用户显式点击「下载增强 OCR」：唯一会联网的路径，且不会被自动触发。 */
  const handleInstallModels = useCallback(async (): Promise<void> => {
    if (installBusy) return;
    setSettingsOpen(true);
    setInstallBusy(true);
    setCancelInstallBusy(false);
    setInstallError(null);
    setInstallNotice(null);
    try {
      const dto = await chapterOcrInstallModels();
      if (!mountedRef.current) return;
      const message =
        dto.message.trim() !== "" ? dto.message : describePaddleInstallResult(dto);
      setInstallNotice(message);
      onNotify?.("success", tr("增强 OCR 模型已安装"), message);
      await refreshEngineStatus();
    } catch (error) {
      if (!mountedRef.current) return;
      const raw = toErrorMessage(error);
      if (chapterErrorCode(raw) === "OCR_PADDLE_INSTALL_CANCELLED") {
        const hint = describeChapterOcrError(raw) ?? raw;
        setInstallNotice(hint);
        onNotify?.("warn", tr("已取消增强 OCR 安装"), hint);
      } else {
        setInstallError(raw);
        onNotify?.("error", tr("增强 OCR 安装失败"), describeChapterOcrError(raw) ?? raw);
      }
      await refreshEngineStatus();
    } finally {
      if (mountedRef.current) {
        setInstallBusy(false);
        setCancelInstallBusy(false);
      }
    }
  }, [installBusy, onNotify, refreshEngineStatus]);

  /** 取消安装（协作式；后端在下一个下载分块检查点退出并清理临时文件）。 */
  const handleCancelInstall = useCallback(async (): Promise<void> => {
    if (!installBusy || cancelInstallBusy) return;
    setCancelInstallBusy(true);
    try {
      const sent = await chapterOcrCancelInstall();
      if (!mountedRef.current) return;
      setInstallNotice(
        sent
          ? tr("已请求取消安装，稍后返回结果。")
          : tr("当前没有进行中的安装。"),
      );
      onNotify?.(
        "warn",
        sent ? tr("正在取消增强 OCR 安装") : tr("没有进行中的安装"),
        sent
          ? tr("正在取消安装。")
          : tr("当前没有进行中的安装。"),
      );
      if (!sent) await refreshEngineStatus();
    } catch (error) {
      if (!mountedRef.current) return;
      setInstallError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setCancelInstallBusy(false);
    }
  }, [cancelInstallBusy, installBusy, onNotify, refreshEngineStatus]);

  /** 切换引擎：记住选择；不清空已识别行（手动修改保留），下次识别用新引擎。 */
  const handleEngineChange = useCallback((next: string): void => {
    if (next === "ai" && allowAi) {
      setAi(readAiChoice());
      writeStoredEngine("ai");
    } else {
      if (!isChapterOcrEngine(next)) return;
      setAi(null);
      setEngine(next);
      writeStoredEngine(next);
    }
    setKeyError(null);
    setOcrError(null);
    setNotice(null);
  }, [allowAi]);

  // Keep key operations outside the collapsible settings panel. Closing it during a
  // keyring prompt must not lose the saved reference or retain a plaintext input.
  const changeStoredKey = async (remove: boolean) => {
    if (!ai || keyBusy || (remove ? !ai.keyRef : !ai.provider.apiKey)) return;
    setKeyError(null);
    if (!remove && !rememberAiChoice(ai)) {
      setKeyError("[OCR_AI_PREFERENCES]");
      return;
    }
    setKeyBusy(true);
    try {
      let keyRef: string | null = null;
      if (remove && ai.keyRef) await chapterAiForgetKey(ai.provider, ai.keyRef);
      else keyRef = await chapterAiSaveKey(ai.provider, isWebUi ? ai.keyRef : null);
      if (!rememberKeyReference(ai, keyRef)) {
        // A WebUI reference cannot be recovered from the server. Do not abandon a
        // new credential when browser storage is blocked or its quota is full.
        if (isWebUi && keyRef && !ai.keyRef) {
          await chapterAiForgetKey(ai.provider, keyRef);
          setKeyError("[OCR_AI_PREFERENCES]");
          return;
        }
        setKeyError("[OCR_AI_PREFERENCES]");
      }
      setAi((current) => current !== ai ? current : {
        ...ai, keyRef, provider: { ...ai.provider, apiKey: null },
        ...(remove ? { models: [], manual: true } : {}),
      });
      setOcrError(null);
    } catch (error) {
      const raw = toErrorMessage(error);
      if (ai.keyRef && chapterErrorCode(raw) === "OCR_AI_KEY_MISSING") {
        setAi((current) => current === ai ? withoutSavedKey(ai) : current);
      }
      setKeyError(raw);
    } finally {
      setKeyBusy(false);
    }
  };

  const clearDraft = useCallback(() => {
    rowsRef.current = [];
    setRecognizedCapturePath(null);
    beforePage.current = [];
    setScan(null);
    setEmbeddedScanError(null);
    setOcr(null);
    loadRows([]);
    setHeldPage(null);
    setOcrError(null);
    setApplyError(null);
    setApplyResult(null);
    setNotice(null);
    setPasteOpen(false);
    setPasteText("");
    setActiveRowIndex(null);
    setRawLineHint(null);
  }, [loadRows]);

  /** 换源、换播放列表或换 MKV 时，先让在途响应失效，再清空上一个目标的内容。 */
  useLayoutEffect(() => {
    if (workScopeRef.current === workScope) return;
    workScopeRef.current = workScope;
    lastEmbeddedRead.current = null;
    generationRef.current += 1;
    actionRef.current = null;
    setBusyKind(null);
    clearDraft();
    previewCaptureRef.current = null;
    setCapture(null);
    setManualCapturePath("");
    setCacheOpen(false);
    setCaptureError(null);
    setPreviewUrl(null);
    setPreviewFailed(false);
    setPreviewLoading(false);
    setZoomOpen(false);
    setPickMkvError(null);
  }, [clearDraft, workScope]);

  useLayoutEffect(() => {
    setDirectCandidates([]);
    setDirectChoice(null);
  }, [titleScope]);

  /** 独立工具直读发现播放列表，只填充下拉选项。 */
  useEffect(() => {
    if (!IS_TAURI_RUNTIME || !allowPickTargetMkv || !directMode) return;
    const generation = generationRef.current;
    const sequence = ++scanSequenceRef.current;
    const scanSource = source.trim();
    let cancelled = false;
    const isCurrentDiscovery = () => !cancelled && isCurrent(generation) && scanSequenceRef.current === sequence;
    chapterScan(scanSource, null)
      .then((dto) => {
        if (!isCurrentDiscovery() || !isChapterScanFor(dto, scanSource, null)) return;
        if (dto.candidates.length > 0) setDirectCandidates(dto.candidates);
      })
      .catch((error: unknown) => {
        if (!isCurrentDiscovery() || actionRef.current !== null) return;
        setOcrError(toErrorMessage(error));
      });
    return () => { cancelled = true; };
  }, [allowPickTargetMkv, directMode, isCurrent, source, titleScope]);

  /** 桌面端截图预览。手工输入的路径在采用前已通过预览校验。 */
  useEffect(() => {
    if (capture === null || capture.flags === "manual") return;
    const generation = generationRef.current;
    let cancelled = false;
    const isCurrentPreview = () => !cancelled && isCurrent(generation) && previewCaptureRef.current === capture;
    chapterPreview(capture.path)
      .then((url) => { if (isCurrentPreview()) setPreviewUrl(url); })
      .catch(() => { if (isCurrentPreview()) setPreviewFailed(true); })
      .finally(() => { if (isCurrentPreview()) setPreviewLoading(false); });
    return () => { cancelled = true; };
  }, [capture, isCurrent]);

  const captureBusy = busyKind === "capture";
  const scanBusy = busyKind === "scan";
  const ocrBusy = busyKind === "ocr";
  const applyBusy = busyKind === "apply";
  const pickMkvBusy = busyKind === "pick-mkv";
  const writeInFlight = writingPaths.has(boundMkvPath);
  const fileBusy = useChapterFileActivity(writeInFlight ? "apply" : pickMkvBusy ? "pick" : null);
  const actionBusy = busyKind !== null;
  const locked = busy || actionBusy || keyBusy;
  const manualCount = editedChapterRowCount(rows);
  const validation = useMemo(() => validateChapterRows(rows), [uiLanguage(), rows]);
  const activeRows = useMemo(() => rows.filter((row) => !row.exclusion), [rows]);
  const activeCount = validation.activeCount;
  const excludedCount = validation.excludedCount;
  const hasRecognizedNames = rows.some((row) => !row.padded);
  /** auto 回退 Windows 的警告单独显著展示（其余警告保持原有合并列表）。 */
  const { fallback, warnings: recognitionWarnings } = chapterWarnings(ocr);
  const manualMenu = ocr && (ocr.menuKind === "episodes" || looksLikeEpisodeMenu(ocr.lines));
  const sequenceSize = ocr ? menuSequenceSize(ocr, menuOrder) : 0;
  const warnings = [
    ...(scan?.warnings ?? []),
    ...(manualMenu ? [] : recognitionWarnings),
  ];
  const hasBoundMkv = boundMkvPath.trim() !== "";
  const boundDisplayName =
    boundMkvFileName.trim() ||
    (boundMkvPath.trim().split(/[\\/]/u).pop() ?? "");
  const directNeedsChoice = directMode && mplsId === null && directCandidates.length > 1;
  const targetReady = embedded || (directMode && !directNeedsChoice) || effectiveTitle !== null;
  const recognizeDisabled =
    locked ||
    engineUnavailable ||
    capture === null ||
    sourceReason !== null ||
    source.trim() === "" ||
    !targetReady;
  const manualDisabled =
    locked || sourceReason !== null || source.trim() === "" || !targetReady;
  /** 待核对 = 占位名或空名（只统计未排除行）。 */
  const pendingRowCount = activeRows.filter(
    (row) => row.padded || row.name.trim() === "",
  ).length;
  const restoreMenu = onRestartMenu ?? onPlayMenu;
  const captureFresh = capture !== null && capture.path !== recognizedCapturePath;
  /** 步骤 ①②③ 始终最多只有 1 个主按钮焦点；全部识别完后把主焦点让给底部「④ 写入 MKV」。 */
  const playPrimary = !embedded && !needsModels && !playerRunning && onPlayMenu !== null && capture === null && rows.length === 0;
  const recognizePrimary = !needsModels && captureFresh && !heldPage;
  const capturePrimary =
    !embedded && !needsModels && !heldPage && !playPrimary &&
    !recognizePrimary && rows.length === 0;
  const totalDurationLabel =
    scan !== null ? formatChapterTimestamp(scan.totalDurationNs) : "—";
  const activeRangeLabel =
    activeRows.length === 0
      ? "—"
      : `${formatChapterTimestamp(activeRows[0].startNs)} → ${formatChapterTimestamp(
          activeRows[activeRows.length - 1].startNs,
        )}`;
  const hasInvalidNames =
    validation.emptyIndices.length > 0 ||
    validation.tooLongIndices.length > 0 ||
    validation.controlCharIndices.length > 0;
  const writeAllowed = can("chapter_apply");
  const canApply = writeAllowed && !embeddedScanError && heldPage === null && hasBoundMkv && scan !== null && activeCount > 0 && !hasInvalidNames &&
    !manualDisabled && !writeInFlight && !fileBusy;
  const applyDisabledReason = !writeAllowed ? tr("当前仅可预览章节，无法写入 MKV。") : fileBusy ?? (
    embeddedScanError ? tr("请重新读取时间轴") : heldPage ? tr("请先决定是否使用这张选集菜单") : !hasBoundMkv
      ? tr("尚未选择目标 MKV，请先点击「选择 MKV…」指定文件")
      : activeCount === 0
        ? tr("没有生效章节")
        : validation.emptyIndices.length > 0
          ? tr("有章节名称为空，请填写、排除或点击「空项填默认名」")
          : validation.tooLongIndices.length > 0
            ? tr("有章节名称超过 {0} 字，请缩短后再写入", CHAPTER_NAME_MAX_LENGTH)
            : validation.controlCharIndices.length > 0
              ? tr("有章节名称包含控制字符，请移除后再写入")
              : locked || writeInFlight
                ? tr("当前有任务进行中")
                : null);

  const pasteLineCount = useMemo(
    () => pasteText.split(/\r?\n/).filter((line) => line.trim() !== "").length,
    [pasteText],
  );
  const batchPreview = useMemo(() => applyBatchPasteNames(rows, pasteText), [uiLanguage(), pasteText, rows]);

  /** 独立模式：在卡内选择要写入章节名的 MKV（只弹系统对话框，不读写文件）。 */
  const handlePickTargetMkv = useCallback(async (): Promise<void> => {
    const generation = beginAction("pick-mkv");
    if (generation === null) return;
    setPickMkvError(null);
    try {
      const picked = await dialogPickFile({
        title: tr("选择要写入章节名的 MKV"),
        defaultPath: boundMkvPath.trim() === "" ? null : boundMkvPath.trim(),
        filters: [{ name: tr("Matroska 视频"), extensions: ["mkv"] }],
      });
      if (picked !== null && isCurrent(generation)) {
        if (onPickMkv) onPickMkv(picked);
        else setPickedMkvPath(picked);
      }
    } catch (error) {
      if (isCurrent(generation)) setPickMkvError(toErrorMessage(error));
    } finally {
      finishAction(generation);
    }
  }, [beginAction, boundMkvPath, finishAction, isCurrent, onPickMkv]);

  const handleCapture = useCallback(async () => {
    const generation = beginAction("capture");
    if (generation === null) return;
    setManualCapturePath("");
    setCaptureError(null);
    setApplyError(null);
    setApplyResult(null);
    try {
      const dto = await chapterCaptureMenu();
      if (!isCurrent(generation)) return;
      previewCaptureRef.current = dto;
      setCapture(dto);
      setHeldPage(null);
      setOcr(null);
      setRecognizedCapturePath(null);
      setPreviewUrl(null);
      setPreviewFailed(false);
      setPreviewLoading(true);
      setZoomOpen(false);
      setNotice(null);
      setOcrError(null);
      setRawLineHint(null);
      onNotify?.(
        "success",
        tr("已截取当前菜单"),
        tr("截图已保存：{0}（{1}）", dto.path, formatBytes(dto.bytes)),
      );
    } catch (error) {
      if (!isCurrent(generation)) return;
      const raw = toErrorMessage(error);
      setCaptureError(raw);
      onNotify?.("error", tr("截取当前菜单失败"), describeChapterOcrError(raw) ?? raw);
    } finally {
      finishAction(generation);
    }
  }, [beginAction, finishAction, isCurrent, onNotify]);

  /** 退盘后仍可使用缓存截图，采用前在后端做相同的预览及路径校验。 */
  const handleUseManualCapture = useCallback(async (browse = false) => {
    if (browse ? !canBrowseCache : !manualCapturePath.trim()) return;
    const generation = beginAction("capture");
    if (generation === null) return;
    try {
      let rawPath = manualCapturePath.trim();
      if (browse) {
        const selected = await dialogPickFile({
          title: tr("用缓存截图校对"),
          defaultPath: capture?.path ?? null,
          filters: [{ name: tr("菜单截图"), extensions: ["png", "jpg", "jpeg", "webp"] }],
        });
        if (!selected || !isCurrent(generation)) return;
        rawPath = selected;
        setManualCapturePath(rawPath);
      }
      previewCaptureRef.current = null;
      setCapture(null);
      setHeldPage(null);
      setOcr(null);
      setRecognizedCapturePath(null);
      setPreviewUrl(null);
      setPreviewFailed(false);
      setPreviewLoading(false);
      setZoomOpen(false);
      setCaptureError(null);
      setNotice(null);
      const url = await chapterPreview(rawPath);
      if (!isCurrent(generation)) return;
      setCapture({ path: rawPath, bytes: 0, flags: "manual", playerPid: null, capturedAtMs: Date.now() });
      setCacheOpen(false);
      setPreviewUrl(url);
      setOcrError(null);
      setRawLineHint(null);
    } catch (error) {
      if (isCurrent(generation)) setCaptureError(toErrorMessage(error));
    } finally {
      finishAction(generation);
    }
  }, [beginAction, canBrowseCache, capture, finishAction, isCurrent, manualCapturePath]);

  const placeMenu = useCallback((scanDto: ChapterScanDto, ocrDto: ChapterOcrDto, previous: ChapterOcrRow[]) => {
    if (!capture) return;
    const targetText = embedded ? tr("MKV 内嵌章节") : effectiveTitle === null
      ? tr("播放列表 {0}", scanDto.playlistId ?? scanDto.playlistPath)
      : tr("标题 #{0} · {1}", effectiveTitle.id, chapterTitleMplsLabel(effectiveTitle));
    setHeldPage(null);
    setScan(scanDto);
    setApplyError(null);
    setApplyResult(null);
    const order = menuOrder;
    const rereading = capture.path === recognizedCapturePath;
    const count = menuSequenceSize(ocrDto, order);
    const latestStart = Math.max(0, scanDto.chapters.length - count);
    let start = 0;
    const fullPageWithProtectedNames = count === scanDto.chapters.length &&
      previous.every((row) => row.padded || row.edited || hasFixedChapterCandidate(row));
    if (count > 0 && previous.length > 0 && !fullPageWithProtectedNames) {
      start = rereading
        ? (pageStart <= latestStart ? pageStart : -1)
        : previous.findIndex((row, position) =>
          position <= latestStart && row.padded && previous.slice(position, position + count)
            .every((item) => item.padded && !item.edited));
    }
    if (!rereading) beforePage.current = buildManualChapterRows(scanDto, previous);
    const merged = buildChapterOcrRows(scanDto, {
      ...ocrDto,
      candidates: start < 0 ? [] : orderedOcrCandidates(ocrDto, order, start),
    }, previous);
    setOcr(ocrDto);
    setRecognizedCapturePath(capture.path);
    if (ocrDto.engine === "ai") {
      // Each remote response is one reversible edit, including the first page.
      loadRows(buildManualChapterRows(scanDto, previous), { menuOrder: order, pageStart: -1 });
      editRows(merged, undefined, { menuOrder: order, pageStart: start });
    } else {
      loadRows(merged, { menuOrder: order, pageStart: start });
    }
    const title = start < 0 ? tr("本页已识别，尚未填入") : previous.length > 0 ? tr("已追加识别当前页") : tr("章节名识别完成");
    setNotice(null);
    onNotify?.(start < 0 ? "warn" : "success", title, tr("{0} · 共 {1} 章", targetText, merged.length));
  }, [capture, editRows, effectiveTitle, embedded, loadRows, menuOrder, onNotify, pageStart, recognizedCapturePath]);

  const handleReadChapters = useCallback(async (mode: "manual" | "ocr", auto = false) => {
    if (manualDisabled || (mode === "ocr" && recognizeDisabled)) return;
    const generation = beginAction("scan");
    if (generation === null) return;
    scanSequenceRef.current += 1;
    if (embedded) lastEmbeddedRead.current = workScope;
    const scanSource = source.trim();
    let readingEmbedded = embedded;
    setOcrError(null);
    setApplyError(null);
    setApplyResult(null);
    setNotice(null);
    setRawLineHint(null);
    try {
      const scanDto = await chapterScan(scanSource, mplsId);
      if (!isCurrent(generation)) return;
      if (!isChapterScanFor(scanDto, scanSource, mplsId)) {
        if (embedded) throw new Error(tr("内嵌章节与当前 MKV 不匹配，请重新读取。"));
        clearDraft();
        throw new Error(tr("[MPLS_PLAYLIST_ID_MISMATCH] 返回的章节时间与当前来源或所选播放列表不一致。"));
      }
      const samePlaylist = scan !== null && sameChapterTimeline(scan, scanDto);
      // 识别前的复核若发现文件变动，保留可供核对的原稿，停止识别、共享和写入。
      if (embedded && mode === "ocr" && scan && !samePlaylist && rowsRef.current.length) {
        throw new Error(tr("内嵌章节与当前 MKV 不匹配，请重新读取。"));
      }
      readingEmbedded = false;
      setEmbeddedScanError(null);
      if (directMode && scanDto.candidates.length > 0) setDirectCandidates(scanDto.candidates);
      if (directMode && mplsId === null && scanDto.candidates.length > 1) {
        setNotice("choose");
        return;
      }
      if (scan !== null && !samePlaylist) clearDraft();
      if (scanDto.chapters.length === 0) {
        clearDraft();
        setScan(scanDto);
        setOcrError(embedded ? tr("此 MKV 没有内嵌章节。") : tr("[CHAPTERS_EMPTY] 播放列表中没有章节标记。"));
        return;
      }
      let previous = samePlaylist ? rowsRef.current : [];
      if (embedded && samePlaylist && scan?.embeddedNames?.some((name, i) => name !== scanDto.embeddedNames?.[i])) {
        // 同一文件的时间点没有变化，但内嵌名有更新。保留手工校正和已采用的盘表名。
        previous = buildManualChapterRows(scanDto, previous);
        setScan(scanDto);
        loadRows(previous, { menuOrder, pageStart });
      }
      const targetText = embedded ? tr("MKV 内嵌章节") : effectiveTitle === null
        ? tr("播放列表 {0}", scanDto.playlistId ?? scanDto.playlistPath)
        : tr("标题 #{0} · {1}", effectiveTitle.id, chapterTitleMplsLabel(effectiveTitle));
      if (mode === "ocr" && capture !== null) {
        setBusyKind("ocr");
        let ocrDto: ChapterOcrDto;
        if (ai) {
          if (!previewUrl || !aiReady(ai)) return;
          const model = ai.model.trim();
          const page = await chapterAiOcr(
            ai.provider, model, previewUrl, scanDto.chapters.length, ai.keyRef, isWebUi ? capture.path : undefined,
          );
          if (!isCurrent(generation)) return;
          ocrDto = aiOcrResult(page, model, capture.path, scanDto.chapters.length);
        } else {
          ocrDto = await chapterOcr(capture.path, scanDto.chapters.length, language, engine);
        }
        if (!isCurrent(generation)) return;
        if (ocrDto.menuKind === "episodes" || looksLikeEpisodeMenu(ocrDto.lines)) {
          // 选集菜单与单集内章节是不同层次的名称，保留已校对草稿等用户选择。
          setHeldPage({ scan: scanDto, ocr: ocrDto });
          return;
        }
        placeMenu(scanDto, ocrDto, previous);
      } else {
        setHeldPage(null);
        setScan(scanDto);
        if (!samePlaylist) loadRows(buildManualChapterRows(scanDto));
        if (!auto) onNotify?.("success", embedded ? tr("已读取 MKV 内嵌章节") : tr("已读取 MPLS 章节时间"),
          tr("{0} · 共 {1} 章", targetText, scanDto.chapters.length));
      }
    } catch (error) {
      if (!isCurrent(generation)) return;
      const raw = toErrorMessage(error);
      if (ai && mode === "ocr") {
        const code = chapterErrorCode(raw);
        if (code === "OCR_AI_KEY_MISSING" && ai.keyRef && !ai.provider.apiKey) setAi(withoutSavedKey(ai));
        if (code === "OCR_AI_AUTH" || code?.startsWith("OCR_AI_KEY_")) setSettingsOpen(true);
      }
      if (readingEmbedded) setEmbeddedScanError(raw);
      else setOcrError(raw);
      const title = mode === "ocr" ? tr("识别章节名失败") : embedded ? tr("读取时间轴失败") : tr("读取 MPLS 章节时间失败");
      if (!auto) onNotify?.("error", title, describeChapterScanError(raw, readingEmbedded) ?? raw);
    } finally {
      finishAction(generation);
    }
  }, [
    ai,
    isWebUi,
    previewUrl,
    beginAction,
    capture,
    clearDraft,
    directMode,
    effectiveTitle,
    embedded,
    engine,
    finishAction,
    isCurrent,
    language,
    manualDisabled,
    menuOrder,
    mplsId,
    onNotify,
    pageStart,
    recognizeDisabled,
    loadRows,
    placeMenu,
    scan,
    source,
    workScope,
  ]);

  // 只自动读取本机内嵌章节。清空草稿后保持空白，识别与写入始终需要用户操作。
  useEffect(() => {
    if (!IS_TAURI_RUNTIME || !embedded || manualDisabled || fileBusy || lastEmbeddedRead.current === workScope) return;
    let cancelled = false;
    queueMicrotask(() => { if (!cancelled) void handleReadChapters("manual", true); });
    return () => { cancelled = true; };
  }, [embedded, fileBusy, handleReadChapters, manualDisabled, workScope]);

  const changePageLayout = (order: ChapterMenuOrder, start: number) => {
    if (locked || !scan || !ocr || !sequenceSize || capture?.path !== recognizedCapturePath) return;
    beginCorrection();
    const baseline = new Map(beforePage.current.map((row) => [row.startNs, row]));
    editRows((previous) => {
      if (start < 0) return previous;
      return buildChapterOcrRows(scan, {
        ...ocr,
        candidates: orderedOcrCandidates(ocr, order, start),
      }, previous.map((row) => {
        const prior = baseline.get(row.startNs);
        if (row.edited || hasFixedChapterCandidate(row) || !prior) return row;
        return { ...prior, edited: false, exclusion: row.exclusion };
      }));
    }, undefined, { menuOrder: order, pageStart: start });
  };

  const beginCorrection = () => {
    setApplyResult(null);
    setApplyError(null);
    setNotice(null);
    setRawLineHint(null);
  };

  /** 清空本次识别/编辑（不删除任何文件；时间与名称都会重新生成）。 */
  const handleClearRows = useCallback(() => {
    if (locked || actionRef.current !== null) return;
    clearDraft();
    setNotice("cleared");
  }, [clearDraft, locked]);

  /** 批量粘贴只填名称，不改动扫描得到的 `startNs`。 */
  const handleBatchApply = useCallback(() => {
    if (locked || batchPreview.appliedCount === 0) return;
    editRows(batchPreview.rows);
    setApplyResult(null);
    setPasteOpen(false);
    setPasteText("");
    setNotice({ pasted: batchPreview.appliedCount });
  }, [batchPreview, editRows, locked]);

  /** 点击 OCR 原始行 → 填入最近聚焦的章节输入框（不解析时间）。 */
  const fillRowFromRawLine = useCallback(
    (text: string) => {
      const nextName = text.trim();
      if (locked || nextName === "") return;
      const targetIndex = activeRowIndex;
      if (targetIndex === null) {
        setRawLineHint(tr("先点击右侧章节输入框，再点原始行即可一键填入"));
        return;
      }
      const targetRow = rowsRef.current.find((row) => row.index === targetIndex);
      if (targetRow === undefined) {
        setRawLineHint(tr("目标章节行已不存在，请重新点击右侧章节输入框。"));
        return;
      }
      if (targetRow.exclusion) {
        setRawLineHint(tr("该章已排除，请先点击「恢复行」再填入。"));
        return;
      }
      setApplyResult(null);
      editRows((previous) =>
        previous.map((row) =>
          row.index === targetIndex
            ? { ...row, name: nextName, edited: true, padded: isPlaceholderChapterName(nextName) }
            : row,
        ),
      );
      const position = rowsRef.current.filter((item) => !item.exclusion).indexOf(targetRow);
      setRawLineHint(tr("已填入第 {0} 章：{1}", position + 1, nextName));
    },
    [activeRowIndex, editRows, locked],
  );

  /** 「下一待核对 ↓」：找下一个占位/空名称行，滚动到视野中心并聚焦全选。 */
  const focusNextPendingRow = useCallback(() => {
    const ordered = rowsRef.current.filter((row) => !row.exclusion);
    if (ordered.length === 0) return;
    const startPosition =
      activeRowIndex === null
        ? -1
        : ordered.findIndex((row) => row.index === activeRowIndex);
    for (let offset = 1; offset <= ordered.length; offset += 1) {
      const base = startPosition < 0 ? -1 : startPosition;
      const next = ordered[(base + offset) % ordered.length];
      if (!next.padded && next.name.trim() !== "") continue;
      const input = rowInputRefs.current.get(next.index);
      if (input === undefined) continue;
      input.focus();
      input.select();
      input.scrollIntoView({ block: "center", behavior: "smooth" });
      return;
    }
  }, [activeRowIndex]);

  const handleApply = useCallback(async () => {
    if (!canApply) return;
    const payload = buildChapterApplyPayload(rows);
    const generation = beginAction("apply");
    if (generation === null) return;
    setWritingPaths((previous) => new Set(previous).add(boundMkvPath));
    setApplyError(null);
    setApplyResult(null);
    try {
      const dto = await chapterApply(boundMkvPath, payload);
      if (!isCurrent(generation)) return;
      setApplyResult(dto);
      setNotice(null);
      onNotify?.("success", tr("章节已写入 MKV"), tr("已写入 {0} 章", dto.chaptersWritten));
    } catch (error) {
      if (!isCurrent(generation)) return;
      const raw = toErrorMessage(error);
      setApplyError(raw);
      onNotify?.("error", tr("写入 MKV 失败"), describeChapterOcrError(raw, isWebUi) ?? raw);
    } finally {
      if (mountedRef.current) {
        setWritingPaths((previous) => {
          const next = new Set(previous);
          next.delete(boundMkvPath);
          return next;
        });
      }
      finishAction(generation);
    }
  }, [beginAction, boundMkvPath, canApply, finishAction, isCurrent, isWebUi, onNotify, rows]);

  const renderError = (prefix: string, raw: string, readingEmbedded = false): ReactNode => {
    const code = chapterErrorCode(raw);
    const hint = describeChapterScanError(raw, readingEmbedded, isWebUi);
    return (
      <div className="chapter-ocr-error" role="alert">
        <div className="chapter-ocr-error-head">
          <strong>{prefix}</strong>
          <MakemkvCopyButton text={raw} label={tr("{0}错误原文", prefix)} />
        </div>
        {code?.startsWith("OCR_AI_")
          ? <TaskDetails message={raw} />
          : <pre className="chapter-ocr-error-text mono">{raw}</pre>}
        {hint !== null && <div className="chapter-ocr-error-hint">{hint}</div>}
        {code === "CHAPTER_PLAYER_NOT_RUNNING" && menuAvailable && onPlayMenu !== null && (
          <div className="chapter-ocr-error-actions">
            <button
              type="button"
              className="btn small primary"
              onClick={onPlayMenu}
              disabled={menuPlayBusy}
            >
              {menuPlayBusy ? tr("正在启动菜单…") : tr("立即播放光盘菜单")}
            </button>
          </div>
        )}
        {code === "MKVPROPEDIT_NOT_FOUND" && toolStatus?.available && <MkvToolSetup />}
        {code === "OCR_PADDLE_MODELS_MISSING" && (
          <div className="chapter-ocr-error-actions">
            <button
              type="button"
              className="btn small primary"
              onClick={() => setSettingsOpen(true)}
            >
              {tr("打开 OCR 设置安装模型")}
            </button>
            {windowsSupported && <button
              type="button"
              className="btn small ghost"
              onClick={() => {
                handleEngineChange("windows");
                setSettingsOpen(false);
              }}
            >
              {tr("改用 Windows 内置 OCR")}
            </button>}
          </div>
        )}
      </div>
    );
  };

  const readButton = (
    <button type="button" className={`btn small ${embedded && !rows.length && !recognizePrimary ? "primary" : "ghost"}`}
      data-chapter-action="manual-scan" onClick={() => void handleReadChapters("manual")}
      disabled={manualDisabled} title={embedded ? tr("读取 MKV 内嵌章节") : tr("仅读取 MPLS 时间")}>
      {embedded ? scanBusy ? tr("读取中…") : scan ? tr("重新读取") : tr("读取 MKV 内嵌章节")
        : scanBusy ? tr("正在读取 MPLS…") : tr("仅读时间 / 手动")}
    </button>
  );

  return (
    <section className="chapter-ocr" data-timeline={embedded ? "mkv" : "mpls"} aria-label={tr("章节命名与写入 MKV")}>
      {/* ── 紧凑头：产物 + 目标标题 + 建议警示 + 设置/收起 ───────────────── */}
      <header className="chapter-ocr-head">
        <div className="chapter-ocr-head-main">
          <h3 className="chapter-ocr-title">{tr("章节命名")}</h3>
          <span
            className={`chapter-ocr-bound mono${hasBoundMkv ? "" : " is-empty"}`}
            title={boundMkvPath || tr("尚未选择目标 MKV")}
          >
            {boundDisplayName !== "" ? boundDisplayName : tr("尚未选择目标 MKV")}
          </span>
          {allowPickTargetMkv && (
            <button
              type="button"
              className="btn small ghost chapter-ocr-pick-mkv"
              data-chapter-action="pick-mkv"
              onClick={() => void handlePickTargetMkv()}
              disabled={locked || !!fileBusy}
              title={fileBusy ?? (hasBoundMkv ? tr("更换 MKV") : tr("选择 MKV"))}
            >
              {pickMkvBusy ? tr("选择中…") : hasBoundMkv ? tr("更换 MKV…") : tr("选择 MKV…")}
            </button>
          )}
        </div>
        <div className="chapter-ocr-head-controls">
          <ChapterTimelineSource timeline={timeline} disabled={busy || applyBusy || pickMkvBusy || !!fileBusy} />
          {!embedded && <label className="chapter-ocr-target-select">
            <span>{directMode ? tr("播放列表") : tr("目标标题")}</span>
            <select
              value={
                directMode
                  ? (selectedDirectPlaylistId ?? "")
                  : (effectiveTitle?.id ?? "")
              }
              disabled={
                busy || applyBusy || pickMkvBusy ||
                (directMode ? directCandidates.length === 0 : candidates.length === 0)
              }
              aria-label={tr("章节命名目标标题")}
              title={
                directMode ? tr("选择播放列表") : tr("选择目标标题")
              }
              onChange={(event) => {
                const raw = event.target.value;
                if (directMode) {
                  setDirectChoice(raw === "" ? null : { scope: titleScope, playlistId: raw });
                  return;
                }
                const next = candidates.find((item) => String(item.id) === raw);
                if (next?.sourceMpls != null) {
                  setTargetChoice({
                    scope: titleScope,
                    titleId: next.id,
                    sourceMpls: next.sourceMpls,
                    automatic: false,
                  });
                }
              }}
            >
              {directMode ? (
                <>
                  <option value="">
                    {directCandidates.length === 0
                      ? tr("自动发现播放列表")
                      : directNeedsChoice ? tr("请选择 MKV 对应的播放列表") : tr("自动选择播放列表")}
                  </option>
                  {directCandidates.map((candidate) => (
                    <option key={candidate.playlistId} value={candidate.playlistId}>
                      {directPlaylistOptionLabel(candidate)}
                    </option>
                  ))}
                </>
              ) : (
                <>
                  <option value="" disabled>
                    {candidates.length === 0 ? tr("（没有可命名的章节标题）") : tr("请选择 MKV 对应的标题")}
                  </option>
                  {candidates.map((item) => (
                    <option key={item.id} value={item.id}>
                      {chapterTitleOptionLabel(item)}
                      {effectiveTitle === null && item.id === suggestion.title?.id ? tr("（建议）") : ""}
                    </option>
                  ))}
                </>
              )}
            </select>
          </label>}
          {effectiveTitle !== null ? (
            <span className="badge ok">
              {activeChoice?.automatic === false ? tr("已手动选定") : tr("已匹配标题")}
            </span>
          ) : !directMode && candidates.length > 0 ? (
            <span
              className="badge warn chapter-ocr-confirm-badge"
              title={suggestionLabel ?? tr(CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT)}
            >
              {activeChoice !== null ? tr("请重新选定目标标题") : tr("请核对并选定目标标题")}
            </span>
          ) : null}
          <div className="chapter-ocr-head-actions">
            <button
              type="button"
              className="btn small ghost"
              aria-expanded={settingsOpen}
              aria-controls={settingsPanelId}
              onClick={() => setSettingsOpen((open) => !open)}
              title={tr("OCR 引擎与模型设置")}
            >
              {tr("OCR 设置{0}", !settingsOpen && ocrLabel ? " · " + ocrLabel : "")}
            </button>
            <button
              type="button"
              className="icon-close"
              data-chapter-action="close"
              onClick={onClose}
              aria-label={tr("收起")}
              title={tr("收起")}
            >
              ×
            </button>
          </div>
        </div>
      </header>

      {(sourceReason !== null || (!embedded && !directMode && targetsUnavailable !== null)) && (
        <div className="hint-line chapter-ocr-target-hint" role="note">
          {sourceReason !== null
            ? tr("章节扫描来源不可用：{0}", sourceReason)
            : targetsUnavailable}
        </div>
      )}

      {pickMkvError !== null && renderError(tr("选择 MKV 失败"), pickMkvError)}

      {busy && (
        <div className="hint-line chapter-ocr-target-hint" role="note">
          {tr("当前有抓取或备份任务进行中，章节操作暂不可用。")}
        </div>
      )}

      {/* ── 提前告知 mkvpropedit：不要编辑完 34 章才发现无法写入 ───────────── */}
      {writeAllowed && toolStatus !== null && !toolStatus.available && (
        <div className="chapter-ocr-tool-warning" role="alert">
          <div className="chapter-ocr-tool-warning-text">
            <strong>{tr("写入章节名需要 MKVToolNix")}</strong>
            <span>{tr("可以先编辑，安装后继续写入。")}</span>
          </div>
          <MkvToolSetup />
        </div>
      )}

      {/* ── OCR 设置抽屉（默认收起；安装/缺模型时自动打开）────────────────── */}
      {settingsOpen && (
        <div className="chapter-ocr-settings" id={settingsPanelId}>
          {!ai && (
            <div className="chapter-ocr-settings-head">
              <strong>{tr("OCR 设置")}</strong>
              <span className="muted" title={engineStatus?.detail ?? engineSummary.statusDetail}>
                {engineStatusBusy ? tr("查询中…") : tr("增强模型 · ") + engineSummary.statusLabel}
              </span>
              <button
                type="button"
                className="btn small ghost"
                data-chapter-action="refresh-engine"
                onClick={() => void refreshEngineStatus()}
                disabled={engineStatusBusy || installBusy}
                title={tr("刷新 OCR 状态")}
              >
                {engineStatusBusy ? tr("查询中…") : tr("刷新状态")}
              </button>
            </div>
          )}

          <div className={ai ? "chapter-ocr-settings-grid chapter-ai-grid" : "chapter-ocr-settings-grid"}>
            <div className="chapter-ocr-settings-block">
              <label className="chapter-ocr-engine-select">
                <span>{tr("OCR 引擎")}</span>
                <select
                  value={ai ? "ai" : engine}
                  data-ai="engine"
                  disabled={locked}
                  aria-label={tr("OCR 引擎")}
                  onChange={(event) => handleEngineChange(event.target.value)}
                >
                  {CHAPTER_OCR_ENGINES.filter((item) => item.value !== "windows" || windowsSupported).map((item) => (
                    <option key={item.value} value={item.value} disabled={item.value === "paddle" && engineStatus?.compiledIn === false}>
                      {item.label}
                    </option>
                  ))}
                  {allowAi && <option value="ai">{tr("AI 视觉模型")}</option>}
                </select>
              </label>
              {isWebUi && loaded && !allowAi && (
                <div className="hint-line" role="note">
                  {can("chapter_apply")
                    ? tr("使用 AI 请通过本机地址、SSH 隧道或同机 HTTPS 反向代理打开。")
                    : tr("只读模式下无法使用 AI。")}
                </div>
              )}
              {!ai && enginePlan.warning !== null && !needsModels && (
                <div className="hint-line chapter-ocr-engine-warning" role="note">
                  {tr("注意 · {0}", enginePlan.warning)}
                </div>
              )}
            </div>

            {ai ? (
              <ChapterAiSettings
                web={isWebUi}
                choice={ai}
                locked={locked}
                keyBusy={keyBusy}
                keyError={keyError}
                onKeyAction={(remove) => void changeStoredKey(remove)}
                onChange={(next) => {
                  if (next.service !== ai.service || next.model !== ai.model ||
                    next.provider.protocol !== ai.provider.protocol || next.provider.baseUrl !== ai.provider.baseUrl) {
                    rememberAiChoice(next);
                  }
                  setAi(next);
                  setKeyError(null);
                  setOcrError(null);
                }}
              />
            ) : (
              <div className="chapter-ocr-settings-block">
                {windowsLanguageRelevant ? (
                  <label className="chapter-ocr-language">
                    <span>{tr("Windows OCR 语言")}</span>
                    <select
                      value={language}
                      disabled={locked}
                      aria-label={tr("Windows OCR 语言")}
                      title={languageUsage.note}
                      onChange={(event) => changeLanguage(event.target.value)}
                    >
                      {CHAPTER_OCR_LANGUAGES.map((item) => (
                        <option key={item.value} value={item.value}>
                          {chapterOcrLanguageLabel(item.value)}
                        </option>
                      ))}
                    </select>
                  </label>
                ) : (
                  <div className="chapter-ocr-settings-note chapter-ocr-paddle-language">
                    {engineStatus?.compiledIn === false ? tr("当前构建不含增强 OCR。") : tr("自动识别日语、英语和中文，可混排。")}
                  </div>
                )}
              </div>
            )}
          </div>

          {!ai && <>
            <div className="chapter-ocr-settings-block">
              {engineStatus && !engineSummary.available && engineSummary.canInstall && (
                <div className="chapter-ocr-settings-note" role="status">
                  {needsModels
                    ? tr("识别菜单需要安装多语种模型。手动填写和粘贴名称可直接使用。")
                    : tr("可选的多语种模型支持日语、英语和中文混排，安装后选择「自动」即可使用。")}
                </div>
              )}

              {engineStatus !== null && !installBusy && engineSummary.canInstall && (
                features.depsInstall ? (
                  <div className="chapter-ocr-engine-install">
                    <button
                      type="button"
                      className={`btn small ${needsModels ? "primary" : "ghost"}`}
                      data-chapter-action="install-models"
                      onClick={() => void handleInstallModels()}
                      disabled={locked || engineStatusBusy}
                      title={tr("下载并安装 PaddleOCR 模型（{0}）", describePaddleBytes(
                        engineStatus.expectedDownloadBytes,
                      ))}
                    >
                      {paddleDownloadButtonLabel(engineStatus.expectedDownloadBytes)}
                    </button>
                  </div>
                ) : (
                  <div className="capability-note">
                    {tr("请在主机上安装模型，或仅读取章节时间并手动填写。")}
                  </div>
                )
              )}

              {engineStatus !== null &&
                !engineSummary.available &&
                !engineSummary.canInstall &&
                !installBusy && (
                  <div className="hint-line" role="note">
                    {engineSummary.availability === "not-compiled"
                      ? tr("单独下载模型无法启用此构建的增强 OCR。")
                      : engineSummary.availability === "override-invalid"
                      ? tr("模型安装已被环境变量覆盖禁用，请修正环境变量。")
                      : tr("当前无法安装模型，请刷新状态或检查模型目录权限。")}
                  </div>
                )}

              {installBusy && (
                <div
                  className="chapter-ocr-engine-installing"
                  role="status"
                  data-install-state="running"
                >
                  <span className="chapter-ocr-spinner" aria-hidden="true" />
                  <span>
                    {tr("正在安装 OCR 模型{0}",
                      engineStatus !== null
                      ? `（${describePaddleBytes(engineStatus.expectedDownloadBytes)}）`
                      : "",
                    )}</span>
                  <button
                    type="button"
                    className="btn small ghost"
                    data-chapter-action="cancel-install"
                    onClick={() => void handleCancelInstall()}
                    disabled={cancelInstallBusy}
                  >
                    {cancelInstallBusy ? tr("正在取消…") : tr("取消安装")}
                  </button>
                </div>
              )}

              {installNotice !== null && (
                <div className="chapter-ocr-install-notice" role="status">
                  {installNotice}
                </div>
              )}
              {installError !== null && renderError(tr("安装增强 OCR 失败"), installError)}
            </div>

            {/* 技术诊断：模型目录只打印一次（installDir 与 modelDir 相同时去重）。 */}
            <details className="chapter-ocr-diagnostics">
              <summary>{tr("模型与工具路径")}</summary>
              <div className="chapter-ocr-diagnostics-body">
                {engineStatus !== null && (
                  <>
                    <div className="chapter-ocr-settings-note">{engineSummary.statusDetail}</div>
                    <div className="mono chapter-ocr-diag-meta">
                      {tr("版本 {0} · 来源 {1}", engineStatus.version, paddleOcrSourceLabel(engineStatus.source, windowsSupported))}
                    </div>
                    <div className="chapter-ocr-diag-line">
                      <span>{tr("模型目录")}</span>
                      <span
                        className="mono chapter-ocr-diag-path"
                        title={engineStatus.modelDir ?? tr("（未解析）")}
                      >
                        {engineStatus.modelDir ?? tr("（未解析）")}
                      </span>
                      {engineStatus.modelDir !== null && (
                        <MakemkvCopyButton text={engineStatus.modelDir} label={tr("模型目录")} />
                      )}
                    </div>
                    {engineStatus.installDir !== engineStatus.modelDir && (
                      <div className="chapter-ocr-diag-line">
                        <span>{tr("安装目录")}</span>
                        <span
                          className="mono chapter-ocr-diag-path"
                          title={engineStatus.installDir}
                        >
                          {engineStatus.installDir}
                        </span>
                        <MakemkvCopyButton text={engineStatus.installDir} label={tr("安装目录")} />
                      </div>
                    )}
                    <div className="muted chapter-ocr-diag-meta">
                      {tr("预计下载 {0} · 已安装 {1}",
                        describePaddleBytes(engineStatus.expectedDownloadBytes),
                        describePaddleBytes(engineStatus.installedBytes),
                      )}
                    </div>
                    {engineStatus.files.length > 0 && (
                      <ul className="chapter-ocr-file-list">
                        {engineStatus.files.map((file) => (
                          <li
                            key={file.name}
                            data-file-state={
                              file.valid ? "valid" : file.present ? "invalid" : "missing"
                            }
                          >
                            <span className="mono">{file.name}</span>
                            <span
                              className={`badge ${
                                file.valid ? "ok" : file.present ? "warn" : "error"
                              }`}
                            >
                              {file.valid ? tr("有效") : file.present ? tr("校验失败") : tr("缺失")}
                            </span>
                            <span className="muted">{describePaddleBytes(file.expectedBytes)}</span>
                          </li>
                        ))}
                      </ul>
                    )}
                  </>
                )}
                {engineStatus === null && (
                  <div className="muted">{tr("尚未取得 PaddleOCR 状态。")}</div>
                )}
                <div className="chapter-ocr-diag-line">
                  <span>mkvpropedit</span>
                  {toolStatus === null ? (
                    <span className="muted">
                      {toolStatusBusy
                        ? tr("检测中…")
                        : toolStatusError !== null
                          ? tr("检测失败（见下方错误信息）")
                          : tr("尚未检测")}
                    </span>
                  ) : toolStatus.available ? (
                    <>
                      <span
                        className="mono chapter-ocr-diag-path"
                        title={toolStatus.toolPath ?? tr("（路径未知）")}
                      >
                        {toolStatus.toolPath ?? tr("（路径未知）")}
                      </span>
                      {(toolStatus.toolSource || toolStatus.toolSourceLabel) && (
                        <span className="badge neutral">{mkvToolSourceLabel(toolStatus.toolSource, toolStatus.toolSourceLabel)}</span>
                      )}
                      {toolStatus.toolPath !== null && (
                        <MakemkvCopyButton text={toolStatus.toolPath} label={tr("mkvpropedit 路径")} />
                      )}
                    </>
                  ) : (
                    <span className="badge warn">{tr("未检测到")}</span>
                  )}
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => void refreshToolStatus()}
                    disabled={toolStatusBusy}
                  >
                    {toolStatusBusy ? tr("检测中…") : tr("重新检测")}
                  </button>
                </div>
                {toolStatusError !== null && renderError(tr("检测 mkvpropedit 失败"), toolStatusError)}
                {engineStatusError !== null &&
                  renderError(tr("查询 PaddleOCR 模型状态失败"), engineStatusError)}
              </div>
            </details>
          </>}
        </div>
      )}

      {ai && (!settingsOpen || aiReady(ai)) && (
        <div className="chapter-ocr-settings-note chapter-ai-summary" role="note">{aiMessage}</div>
      )}

      {/* ── 4 步动作条 + 右侧工具（1100px 下自然换行）──────────────────────── */}
      <div className="chapter-ocr-actions" role="toolbar" aria-label={tr("章节 OCR 操作")}>
        <div className="chapter-ocr-actions-steps">
          {embedded && readButton}
          {embedded && (
            <button type="button" className="btn small ghost" data-chapter-action="cached-menu"
              aria-expanded={cacheOpen} onClick={() => setCacheOpen((open) => !open)}>
              {tr("用缓存截图校对")}
            </button>
          )}
          {menuAvailable && features.playback &&
            (playerRunning ? (
              <>
                <span className="chapter-ocr-running-badge" title={tr("可直接截取当前菜单")}>
                  {tr("✓ 菜单播放中")}
                </span>
                {restoreMenu !== null && (
                  <button
                    type="button"
                    className="btn small ghost"
                    data-chapter-action="restart-menu"
                    onClick={restoreMenu}
                    disabled={locked || menuPlayBusy}
                    title={tr("重启原盘菜单")}
                  >
                    {menuPlayBusy ? tr("正在重启菜单…") : tr("重启菜单")}
                  </button>
                )}
              </>
            ) : onPlayMenu !== null ? (
              <button
                type="button"
                className={`btn small ${playPrimary ? "primary" : "ghost"}`}
                data-chapter-action="play-menu"
                onClick={onPlayMenu}
                disabled={locked || menuPlayBusy}
                title={tr("启动原盘菜单，进入章节页后回来截取")}
              >
                {menuPlayBusy ? tr("正在启动菜单…") : tr("① 播放光盘菜单")}
              </button>
            ) : null)}
          {canCapture ? (
            <button
              type="button"
              className={`btn small ${capturePrimary ? "primary" : "ghost"}`}
              data-chapter-action="capture"
              onClick={() => void handleCapture()}
              disabled={locked}
            >
              {captureBusy ? tr("正在截取…") : capture === null ? tr("② 截取当前菜单") : tr("② 重新截取当前菜单")}
            </button>
          ) : null}
          {(!embedded || capture) && <button
            type="button"
            className={`btn small ${recognizePrimary ? "primary" : "ghost"}`}
            data-chapter-action="recognize"
            onClick={() => void handleReadChapters("ocr")}
            disabled={recognizeDisabled}
            title={
              sourceReason !== null
                ? tr("章节来源不可用：{0}", sourceReason)
                : source.trim() === ""
                  ? tr("请先选择盘符 / ISO / BDMV 目录")
                  : !targetReady
                    ? directMode ? tr("请先选择播放列表") : tr("请先选择目标标题")
                    : capture === null
                      ? tr("请先截取当前菜单")
                      : ai ? aiMessage
                      : hasRecognizedNames
                        ? tr("更新识别结果，保留手动校对的名称")
                        : enginePlan.warning ??
                          (directMode
                            ? tr("读取 MPLS 时间并识别章节名")
                            : tr("使用「{0}」识别章节名", CHAPTER_OCR_ENGINES.find((item) => item.value === engine)?.label ?? engine))
            }
          >
            {scanBusy
              ? embedded ? tr("读取中…") : tr("正在读取 MPLS…")
              : ocrBusy
                ? ai ? tr("AI 识别中…") : tr("正在 OCR…")
                : embedded ? ai ? tr("AI 识别截图") : tr("OCR 识别截图")
                : ai ? tr("③ AI 识别本页")
                : capture && !captureFresh
                  ? tr("③ 重新识别")
                  : hasRecognizedNames ? tr("③ 追加识别当前页") : tr("③ 识别章节名")}
          </button>}
        </div>
        <div className="chapter-ocr-actions-utils">
          {!embedded && readButton}
          <button
            type="button"
            className="btn small ghost"
            aria-expanded={pasteOpen}
            data-chapter-action="batch-paste"
            onClick={() => setPasteOpen((open) => !open)}
            disabled={locked || rows.length === 0}
            title={
              rows.length === 0 ? tr("先生成章节行") : tr("粘贴章节名，按行填入")
            }
          >
            {tr("批量粘贴")}
          </button>
          {rows.length > 0 && (
            <button
              type="button"
              className="btn small ghost"
              data-chapter-action="clear-rows"
              onClick={handleClearRows}
              disabled={locked}
              title={tr("清空本次识别与编辑")}
            >
              {tr("清空重识")}
            </button>
          )}
        </div>
      </div>

      {(embedded ? cacheOpen : !canCapture) && (
        <div className="chapter-ocr-manual-capture">
          <div className="capability-note">
            {canBrowseCache ? tr("请选择 cache/chapter-menu 中的菜单截图，或从「截图详情」复制完整路径。")
              : tr("浏览器端仅支持读取主机上的菜单截图缓存（cache/chapter-menu）。请填写截图完整路径，可从桌面端的「截图详情」复制。")}
          </div>
          <div className="mkv-inline-row">
            <input
              type="text"
              className="cd-input mono"
              value={manualCapturePath}
              spellCheck={false}
              autoComplete="off"
              placeholder={tr("章节菜单缓存中的截图绝对路径")}
              aria-label={isWebUi ? tr("服务器菜单截图路径") : tr("菜单截图路径")}
              disabled={locked}
              onChange={(event) => setManualCapturePath(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") void handleUseManualCapture();
              }}
            />
            {canBrowseCache && (
              <button
                type="button"
                className="btn small ghost"
                data-chapter-action="browse-cache"
                onClick={() => void handleUseManualCapture(true)}
                disabled={locked}
              >
                {tr("浏览…")}
              </button>
            )}
            <button
              type="button"
              className="btn small ghost"
              onClick={() => void handleUseManualCapture()}
              disabled={locked || manualCapturePath.trim() === ""}
            >
              {captureBusy ? tr("正在验证截图…") : capture !== null ? tr("更新截图") : tr("使用该截图")}
            </button>
          </div>
        </div>
      )}

      {pasteOpen && rows.length > 0 && (
        <div className="chapter-ocr-paste">
          <div className="chapter-ocr-paste-head">
            <strong>{tr("批量粘贴章节名")}</strong>
            <span className="muted">{tr("可粘贴完整章节列表，或依次粘贴生效章节的名称。")}</span>
          </div>
          <textarea
            className="chapter-ocr-paste-input"
            value={pasteText}
            rows={6}
            spellCheck={false}
            placeholder={tr("01. Opening\n2、The Journey\n1984\n2001: A Space Odyssey\n第1章 序章")}
            aria-label={tr("批量粘贴章节名")}
            onChange={(event) => setPasteText(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.stopPropagation();
                setPasteOpen(false);
              }
            }}
          />
          <div className="chapter-ocr-paste-foot">
            <span className="muted">
              {tr("非空行 {0} · {1} · 将填入 {2} 行",
                pasteLineCount,
                batchPreview.fullList ? tr("按原章节顺序") : tr("按生效章节顺序"),
                batchPreview.appliedCount,
              )}
            </span>
            <button
              type="button"
              className="btn small primary"
              onClick={handleBatchApply}
              disabled={locked || batchPreview.appliedCount === 0}
            >
              {tr("填入章节名")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              onClick={() => setPasteOpen(false)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {captureError !== null && renderError(canCapture && !manualCapturePath ? tr("截取菜单失败") : tr("加载缓存截图失败"), captureError)}
      {embeddedScanError && renderError(tr("读取时间轴失败"), embeddedScanError, true)}
      {ocrError !== null && renderError(tr("读取/识别章节失败"), ocrError)}

      {notice !== null && (
        <div className="chapter-ocr-notice" role="status">
          {notice === "choose" ? tr("发现多个播放列表，请先选择与目标 MKV 对应的播放列表。")
            : notice === "cleared" ? tr("已清空本次识别与编辑。")
            : tr("批量粘贴完成，已填入 {0} 个章节名。", notice.pasted)}
        </div>
      )}

      {fallback && (
        <div className="chapter-ocr-fallback-warning" role="alert" data-chapter-fallback="1">
          <strong>{tr("PaddleOCR 运行失败，已改用 Windows 内置 OCR")}</strong>
          <span>{fallback.code}</span>
          <details><summary>{tr("原始输出与诊断")}</summary><pre>{fallback.detail}</pre></details>
        </div>
      )}

      {warnings.length > 0 && (
        <div className="hint-line" role="note">
          {tr("警告 · {0}{1}", warnings.slice(0, 4).join("；"), warnings.length > 4 ? tr("（另有 {0} 条）", warnings.length - 4) : "")}
        </div>
      )}

      {heldPage && (
        <div className="chapter-page-check" role="status">
          <span>{tr("这页可能是选集菜单，未填入章节。可切到章节页重新截取。")}</span>
          <button className="btn small ghost" type="button" disabled={locked}
            data-chapter-action="skip-menu"
            onClick={() => {
              if (!rows.length) {
                setScan(heldPage.scan);
                loadRows(buildManualChapterRows(heldPage.scan));
              }
              setHeldPage(null);
            }}>{rows.length ? tr("保留当前草稿") : tr("只用时间点")}</button>
          <button className="btn small ghost" type="button" disabled={locked}
            onClick={() => {
              // 选集号是整部作品中的编号，不能直接当成片内章号。
              if (!rows.length) {
                setScan(heldPage.scan);
                loadRows(buildManualChapterRows(heldPage.scan));
              }
              setOcr(heldPage.ocr);
              setRecognizedCapturePath(capture?.path ?? null);
              setHeldPage(null);
              setRawLineHint(null);
            }}
            data-chapter-action="use-menu">{tr("逐条选用")}</button>
        </div>
      )}

      {detached.portal}
      {/* ── 并排校对：菜单截图/原始 OCR ∥ 章节名编辑器 ─────────────────────── */}
      {(capture !== null || rows.length > 0) && (
        <div className="chapter-ocr-body">
          {capture && <div className="chapter-ocr-preview">
            <div className="chapter-ocr-preview-head">
              <span>{tr("菜单预览")}</span>
              {windowsLanguageRelevant && !settingsOpen && (
                <select className="chapter-quick-language" value={language} disabled={locked}
                  aria-label={tr("菜单识别语言")} title={tr("选择菜单语言后，点识别或重新识别")}
                  onChange={(event) => changeLanguage(event.target.value)}>
                  {CHAPTER_OCR_LANGUAGES.map((item) => (
                    <option key={item.value} value={item.value}>{item.label}</option>
                  ))}
                </select>
              )}
              <button type="button" className="btn small ghost" data-chapter-action="popout"
                title={tr("在独立窗口中查看菜单，重新截取时同步更新")} onClick={detached.open}
                disabled={previewUrl === null || previewFailed}>
                <svg width="13" height="13" viewBox="0 0 16 16" stroke="currentColor" strokeWidth="1.5"
                  fill="none" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <path d="M7 3H3a1 1 0 0 0-1 1v9a1 1 0 0 0 1 1h9a1 1 0 0 0 1-1V9M9 2h5v5M14 2 7.5 8.5"/>
                </svg>{tr("独立窗口")}
              </button>
            </div>
            <div
              className={`chapter-ocr-preview-frame${
                previewUrl !== null && !previewFailed ? " is-zoomable" : ""
              }`}
              role={previewUrl !== null && !previewFailed ? "button" : undefined}
              tabIndex={previewUrl !== null && !previewFailed ? 0 : undefined}
              aria-label={
                previewUrl !== null && !previewFailed ? tr("点击放大菜单截图") : undefined
              }
              onClick={() => {
                if (previewUrl !== null && !previewFailed) setZoomOpen(true);
              }}
              onKeyDown={(event) => {
                if (
                  (event.key === "Enter" || event.key === " ") &&
                  previewUrl !== null &&
                  !previewFailed
                ) {
                  event.preventDefault();
                  setZoomOpen(true);
                }
              }}
            >
              {previewUrl !== null && !previewFailed ? (
                <img src={previewUrl} alt={tr("当前光盘菜单截图")} onError={() => setPreviewFailed(true)} />
              ) : (
                <div className="chapter-ocr-preview-empty">
                  {previewLoading ? tr("正在加载菜单截图…") : tr("预览图无法加载，可重新截取。")}
                </div>
              )}
            </div>
            {detached.problem && <div className="hint-line" role="alert">{detached.problem}</div>}
            <details className="chapter-ocr-preview-details">
              <summary>{tr("截图详情")}</summary>
              <div className="chapter-ocr-preview-tech mono">
                {capture.flags} · {formatBytes(capture.bytes)} · PID{" "}
                {capture.playerPid ?? "—"}
              </div>
              <div className="chapter-ocr-preview-path">
                <span className="mono" title={capture.path}>
                  {capture.path}
                </span>
                <MakemkvCopyButton text={capture.path} label={tr("菜单截图路径")} />
              </div>
            </details>
            {!heldPage && ocr !== null && (
              <details className="chapter-ocr-raw" open={manualMenu || undefined}>
                <summary>{ocr.engine === "ai"
                  ? tr("模型返回的标题（{0}）", ocr.lines.length)
                  : tr("OCR 原始文本（{0} 行）", ocr.lines.length)}</summary>
                <p className="chapter-ocr-engine-result">{chapterOcrEngineResultDetail(ocr)}</p>
                {manualMenu ? <p className="muted">{tr("选择章节后点击一行填入。集号不会作为章号。")}</p>
                  : ocr.readingOrder === "numbered" && <p className="muted">{tr("本页按菜单编号匹配。")}</p>}
                {ocr.lines.length === 0 ? (
                  <div className="muted chapter-ocr-raw-empty">
                    {tr("本次 OCR 未返回原始行文本；可直接在右侧逐行编辑。")}
                  </div>
                ) : (
                  <div className="chapter-ocr-raw-list">
                    {ocr.lines.map((line, lineIndex) => (
                      <button
                        key={`${lineIndex}-${line.text}`}
                        type="button"
                        className="chapter-ocr-raw-line"
                        onClick={() => {
                          const captions = manualMenu ? [] : ocr.candidates.filter((item) =>
                            !item.padded && item.lineText === line.text);
                          fillRowFromRawLine(ocr.engine === "ai" ? line.text
                            : captions.length === 1 ? captions[0].name : menuLineName(line.text));
                        }}
                        disabled={locked}
                        title={tr("先点击右侧章节输入框，再点这里即可一键填入")}
                      >
                        <span className="chapter-ocr-raw-index">{lineIndex + 1}</span>
                        <span className="chapter-ocr-raw-text">{line.text}</span>
                      </button>
                    ))}
                  </div>
                )}
              </details>
            )}
            {rawLineHint !== null && (
              <div className="chapter-ocr-raw-hint" role="status">
                {rawLineHint}
              </div>
            )}
          </div>}

          <div className="chapter-ocr-rows">
            <div className="chapter-ocr-rows-head">
              <div className="chapter-ocr-summary">
                <strong>{rows.length ? activeCount + tr(" 章") : tr("章节名称")}</strong>
                {excludedCount > 0 && <span>{tr("排除 {0} 章", excludedCount)}</span>}
                {scan && <span>{totalDurationLabel} · {embedded ? "MKV" : "MPLS"}</span>}
                {validation.placeholderCount > 0 && (
                  <span className="chapter-pending">{tr("{0} 个待核对", validation.placeholderCount)}</span>
                )}
                {pendingRowCount > 0 && (
                  <button
                    type="button"
                    className="btn small ghost chapter-ocr-next-pending"
                    data-chapter-action="next-pending"
                    onClick={focusNextPendingRow}
                    disabled={locked}
                    title={tr("跳到下一个待核对章节")}
                  >
                    {tr("下一待核对 ↓")}
                  </button>
                )}
              </div>
              {rows.length > 0 && (
                <div className="chapter-edit-actions">
                  {manualCount > 0 && <span>{tr("已改 {0} 处", manualCount)}</span>}
                  <button type="button" className="btn small ghost" disabled={locked || !canUndo}
                    title={tr("撤销 (Ctrl+Z)")} data-chapter-action="undo" onClick={() => { beginCorrection(); undo(); }}>{tr("撤销")}</button>
                  <button type="button" className="btn small ghost" disabled={locked || !canRedo}
                    title={tr("重做 (Ctrl+Shift+Z)")} data-chapter-action="redo" onClick={() => { beginCorrection(); redo(); }}>{tr("重做")}</button>
                </div>
              )}
            </div>

            {!heldPage && !embeddedScanError && guide && scan && guideFill && (
              <div className="chapter-ocr-rows-head chapter-guide" role="status">
                <strong>{tr("盘表 · {0}", guide.name.trim() || tr("标题 #{0}", guide.titleId))}</strong>
                {!guideFill.aligned ? (
                  <span className="chapter-pending">{guide.chapterNames.length === scan.chapters.length
                    ? tr("章节顺序或时间点不一致，请重新读取时间轴。")
                    : tr("盘表 {0} 章，时间轴 {1} 章，无法逐章对应。", guide.chapterNames.length, scan.chapters.length)}</span>
                ) : guideFill.count ? (
                  <button type="button" className="btn small ghost" disabled={locked}
                    data-chapter-action="fill-guide-names"
                    title={tr("只填未编辑的空位，保留内嵌名和已校对的名称。")}
                    onClick={() => {
                      beginCorrection();
                      editRows((current) => fillChapterGuideNames(scan, current, guide.chapterNames).rows);
                    }}>{tr("用盘表填空（{0}）", guideFill.count)}</button>
                ) : <span>{tr("盘表没有可补填的名称")}</span>}
              </div>
            )}

            {!heldPage && !manualMenu && ocr && sequenceSize > 0 && capture?.path === recognizedCapturePath &&
              (ocr.layout || sequenceSize < rows.length || pageStart < 0) && (
              <div className="chapter-ocr-rows-head">
                {ocr.layout && <label className="chapter-ocr-engine-select">
                  <span>{tr("无编号菜单排序")}</span>
                  <select aria-label={tr("无编号菜单排序")} value={menuOrder} disabled={locked}
                    onChange={(event) => changePageLayout(event.target.value as ChapterMenuOrder, pageStart)}>
                    {CHAPTER_MENU_ORDERS.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
                  </select>
                </label>}
                {(pageStart < 0 || sequenceSize < rows.length) && (
                  <label className="chapter-ocr-engine-select">
                    <span>{tr("本页起始章")}</span>
                    <select aria-label={tr("本页起始章")} value={pageStart} disabled={locked}
                      onChange={(event) => changePageLayout(menuOrder, Number(event.target.value))}>
                      {pageStart < 0 && <option value={-1} disabled>{tr("请选择起始章")}</option>}
                      {rows.slice(0, Math.max(1, rows.length - sequenceSize + 1)).map(({ index }) => (
                        <option key={index} value={index}>{tr("第 {0} 章", index + 1)}</option>
                      ))}
                    </select>
                  </label>
                )}
                {pageStart < 0 ? (
                  <span role="alert">{tr("没有足够的连续空位，本页尚未填入。请选择本页起始章，替换对应的未手改标题。")}</span>
                ) : (
                  <span className="muted">{tr("只调整本页候选，保留时间和手动改名。")}</span>
                )}
              </div>
            )}

            {rows.length === 0 ? (
              <div className="chapter-ocr-rows-empty">
                {heldPage ? tr("选集页通常列出整卷集数。这里编辑的是单个视频的章节。")
                  : embedded ? tr("读取 MKV 内嵌章节后，可编辑、粘贴或识别名称。")
                  : tr("识别菜单中的章节或曲目名，也可点「仅读时间 / 手动」粘贴歌单。")}
              </div>
            ) : (
              <ChapterNameTable rows={rows} embedded={embedded} locked={locked} inputs={rowInputRefs.current}
                onFocus={setActiveRowIndex} onBlur={finishTyping}
                onHistory={(forward) => { beginCorrection(); if (forward) redo(); else undo(); }}
                onEdit={(change, typing) => {
                  beginCorrection();
                  editRows(change, typing);
                }} />
            )}
          </div>
        </div>
      )}

      {/* ── 吸底写入条：始终可见的校验摘要 + 单个主 CTA ───────────────────── */}
      {rows.length > 0 && (
        <div className="chapter-ocr-apply" role="region" aria-label={tr("写入 MKV")}>
          <div className="chapter-ocr-apply-main">
            <div className="chapter-ocr-apply-info">
              <span className="chapter-ocr-apply-count">
                {activeCount === 0
                  ? tr("没有生效章节")
                  : tr("将写入 {0} 个章节", activeCount)}
              </span>
              {activeCount > 0 && (
                <span className="mono chapter-ocr-apply-range">{activeRangeLabel}</span>
              )}
              {validation.emptyIndices.length > 0 && (
                <span className="badge error">
                  {tr("{0} 个章节名称为空，请填写或排除", validation.emptyIndices.length)}
                </span>
              )}
              {validation.placeholderCount > 0 && (
                <span className="badge warn">
                  {tr("{0} 个 Chapter N 占位名", validation.placeholderCount)}
                </span>
              )}
              {validation.duplicateNamesCount > 0 && (
                <span className="badge warn">{tr("{0} 个重名", validation.duplicateNamesCount)}</span>
              )}
              {validation.tooLongIndices.length > 0 && (
                <span className="badge error">
                  {tr("{0} 个名称过长", validation.tooLongIndices.length)}
                </span>
              )}
              {validation.controlCharIndices.length > 0 && (
                <span className="badge error">
                  {tr("{0} 个含控制字符", validation.controlCharIndices.length)}
                </span>
              )}
            </div>
            <div className="chapter-ocr-apply-actions">
              {validation.emptyIndices.length > 0 && (
                <button
                  type="button"
                  className="btn small ghost"
                  data-chapter-action="fill-empty"
                  disabled={locked}
                  title={tr("空名称填为 Chapter N")}
                  onClick={() => {
                    setApplyResult(null);
                    editRows((previous) => fillEmptyAndPlaceholderDefaults(previous));
                  }}
                >
                  {tr("空项填默认名")}
                </button>
              )}
              <span
                className="mono chapter-ocr-apply-target"
                title={boundMkvPath || tr("尚未选择目标 MKV")}
              >
                {hasBoundMkv ? boundDisplayName : tr("尚未选择目标 MKV")}
              </span>
              {hasBoundMkv && (
                <MakemkvCopyButton text={boundMkvPath} label={tr("MKV 产物路径")} />
              )}
              <button
                type="button"
                className={`btn small ${(needsModels && settingsOpen) || recognizePrimary || heldPage ? "ghost" : "primary"}`}
                data-chapter-action="apply"
                disabled={!canApply}
                title={applyDisabledReason ?? tr("写入当前章节名")}
                onClick={() => void handleApply()}
              >
                {applyBusy ? tr("正在写入…") : validation.placeholderCount
                  ? tr("保留 {0} 个默认名写入 MKV", validation.placeholderCount)
                  : embedded ? tr("写入 MKV（{0} 章）", activeCount) : tr("④ 写入 MKV（{0} 章）", activeCount)}
              </button>
            </div>
          </div>
          {scan !== null && (
            <div className="chapter-ocr-apply-meta">
              <span className="mono">{embedded ? tr("MKV 内嵌章节") : "MPLS"} {scan.playlistId === null ? scan.playlistPath : `${scan.playlistId}.mpls`}</span>
            </div>
          )}
          {applyResult !== null && (
            <div className="chapter-ocr-success" role="status">
              <span className="badge ok">{tr("已写入 {0} 章", applyResult.chaptersWritten)}</span>
              <TaskDetails message={applyResult.message} />
              <MakemkvCopyButton text={applyResult.toolPath} label={tr("mkvpropedit 工具路径")} />
            </div>
          )}
          {applyError !== null && renderError(tr("写入 MKV 失败"), applyError)}
        </div>
      )}

      {zoomOpen && previewUrl !== null && !previewFailed && (
        <div
          className="chapter-ocr-lightbox"
          role="dialog"
          aria-modal="true"
          aria-label={tr("菜单截图放大核对")}
          onClick={() => setZoomOpen(false)}
        >
          <button
            type="button"
            className="chapter-ocr-lightbox-close"
            onClick={(event) => {
              event.stopPropagation();
              setZoomOpen(false);
            }}
          >
            {tr("关闭（Esc）")}
          </button>
          <img
            src={previewUrl}
            alt={tr("菜单截图放大核对")}
            onClick={(event) => event.stopPropagation()}
          />
        </div>
      )}
    </section>
  );
}
