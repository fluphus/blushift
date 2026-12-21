import { tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { uiLanguage } from "../i18n/locale.ts";
import { MediaIcon, MediaStart } from "./MediaStart";
import { Fragment, type ReactNode, useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from "react";
import { useBdRipProgress } from "../hooks/useBdRipProgress";
import {
  BD_RIP_UNKNOWN_SCOPE,
  bdRipDriveScopeKey,
  EMPTY_BD_RIP_JOBS,
  getBdRipJob,
} from "../lib/parallelRipJobs";
import {
  bdRipSnapshotReducer,
  discProbeSnapshotReducer,
  subscribeWebUiTaskSnapshot,
} from "../lib/webUiTaskSnapshot";
import {
  parseRipStartedAtMs,
  resolveRipMediaKind,
  ripTitleSizes,
} from "../lib/ripRate";
import type { RipMediaKind } from "../lib/ripRate";
import { useRipRate } from "../hooks/useRipRate";
import { useDiscProbeProgress } from "../hooks/useDiscProbeProgress";
import { useTitleThumbnailProgress } from "../hooks/useTitleThumbnailProgress";
import {
  THUMBNAIL_IDLE_MS,
  THUMBNAIL_LOOKUP_SIZE,
  canAutoThumbnail,
  missingThumbnailItems,
  rankedThumbnailTitles,
  thumbnailBase,
} from "../lib/titleThumbnails";
import { useVendorLinkOpen, useVendorLinks } from "../hooks/useVendorLinks";
import {
  HK_HOSTS_WORKAROUND,
  HK_MANUAL_STEPS,
  THUMBNAIL_PRESETS,
  bdMediaKindLabel,
  bdPhaseLabel,
  bdResultBadgeClass,
  bdResultStatusLabel,
  bdRipErrorCode,
  compareThumbnailFrames,
  defaultSelectedTitleIds,
  titleChoices,
  describeBdRipError,
  describeThumbnailError,
  describeTitlePreviewError,
  discProbePhaseLabel,
  discProbeRetryDiagnostics,
  fakeBadgeLabel,
  formatBytesLabel,
  formatElapsedMs,
  genericStallBannerModel,
  hkBannerModel,
  isBdTerminalPhase,
  isTerminatedAfterSaveWarning,
  isThumbnailCapableTitle,
  looksLikeUhd,
  resultHkNote,
  successWarningNote,
  suspiciousFrameSeconds,
  thumbnailEstimateText,
  thumbnailPresetSeconds,
  titleMplsLabel,
  titleNameLabel,
  titleSizeLabel,
  titleStreamsLabel,
  toThumbnailItem,
} from "../lib/bdrip";
import { isAbsoluteMediaPath, newOutputPath } from "../lib/mediaPaths";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  chapterOcrMkvRows,
  isMkvOutput,
  resolveChapterScanSource,
} from "../lib/chapterOcr";
import { copyText } from "../lib/clipboard";
import { findVendorLinks, shouldGuideMakemkvInstall } from "../lib/deps";
import {
  driveScopeKey,
  getDiscProbeScope,
  probingScopes,
  routeProbeEventKey,
  sourceScopeKey,
} from "../lib/discProbeState";
import type { DiscProbeScopeKey, DiscProbeStateByScope } from "../lib/discProbeState";
import { formatDriveBadge, formatTime } from "../lib/format";
import {
  canReuseLocalValue,
  discRipKindToLocalKind,
  localKindToDiscRipKind,
  setLocalMediaSource,
  useLocalMediaSource,
} from "../lib/localMediaSource";
import type { LocalMediaSource } from "../lib/localMediaSource";
import {
  getSelectedDrive,
  setSelectedDrive,
  useSelectedDrive,
} from "../lib/selectedDrive";
import {
  MAKEMKV_SOURCE_KINDS,
  describeMakemkvBackupErrorCode,
  describeMakemkvCliError,
  devDeviceLetter,
  expectedRobotSource,
  isMakemkvBackupTerminalPhase,
  makemkvBackupPhaseLabel,
  makemkvBackupResultBadgeClass,
  makemkvBackupResultLabel,
  makemkvSourceKindLabel,
  makemkvSourceKindSpec,
  robotSourceMatches,
  summarizeMakemkvSettings,
  validateSourceValue,
} from "../lib/makemkv-cli";
import { libmmbdAvailability } from "../lib/probe";
import { discMenuPlan, titlePreviewPlan } from "../lib/titlePreview";
import {
  archiveRecord,
  depsDeployLibmmbd,
  describeDriveLeaseError,
  describeLocalMediaError,
  dialogPickFile,
  dialogPickFolder,
  discListDrives,
  discListTitles,
  discProbeCancel,
  discProbeDrive,
  discProbeStatus,
  discTitleThumbnailCancel,
  discTitleThumbnails,
  makemkvBackupCancel,
  makemkvBackupStart,
  makemkvBackupStatus,
  makemkvCliSettingsGet,
  makemkvRipCancel,
  makemkvRipStart,
  makemkvRipStatus,
  notifyArchiveChanged,
  openOutputDir,
  playerPlanLocalMedia,
  playerStart,
  playerStatus,
  playerStop,
  resolveJreHome,
  resolveMpvPath,
  toErrorMessage,
} from "../lib/ipc";
import type { DialogFilter } from "../lib/ipc";
import type {
  ArchiveCaptureStatus,
  ArchiveDiscKind,
  ArchiveRecordInput,
  ArchiveTitleDto,
  BdHkDownloadDto,
  BdRipEventDto,
  BdRipJobStatusDto,
  BdRipLastJobDto,
  BdRipResultStatus,
  BdSourceKind,
  BdTitleDto,
  DiscListTitlesRequest,
  DiscProbeEventDto,
  DiscProbeStatusDto,
  DiscTitlesDto,
  DriveSummary,
  MakemkvBackupEventDto,
  MakemkvBackupJobStatusDto,
  MakemkvBackupLastJobDto,
  MakemkvBackupStartedDto,
  MakemkvCliSettings,
  PlayerEnv,
  TitleThumbnailFrameDto,
  TitleThumbnailItemRequest,
  TitleThumbnailPreset,
  TitleThumbnailsRequest,
} from "../lib/types";
import type { ProbeRow } from "../lib/probe";
import { useMakemkvBackupProgress } from "../hooks/useMakemkvBackupProgress";
import { useDiscEventsContext } from "./DiscEventsProvider";
import { useOptionalGlobalTaskMonitor, useSharedDriveLeases } from "./GlobalTaskMonitor";
import { DiscMetadata } from "./DiscMetadata";
import { guidedTargets, ripEpisodeTargets } from "../lib/episodeMetadata";
import { discIdentity, guideOptions } from "../lib/discGuide";
import { isStagedCapture } from "../lib/captureHistory";
import { ExistingCaptureHint } from "./ExistingCaptureHint";
import { ChapterDraftScope } from "./ChapterDraftScope";
import { ChapterOcrCard } from "./ChapterOcrCard";
import { ExternalPlayActions } from "./ExternalPlayActions";
import type { ChapterOcrCardStatus } from "./ChapterOcrCard";
import { MkvSplitCard } from "./MkvSplitCard";
import type { MkvSplitCardStatus } from "./MkvSplitCard";
import { ErrorNote } from "./ErrorNote";
import { MakeMkvGuideBanner } from "./MakeMkvGuide";
import { RipRateStatsLine, RipTaskTime } from "./RipRateStatsLine";
import { usePlayerEventsContext } from "./PlayerEventsProvider";
import { useToast } from "./Toast";

export interface DiscRipExternalSource {
  mode: "disc" | "nonDisc";
  drive: string;
  drives?: DriveSummary[] | null;
}

export interface DiscRipPanelProps {
  /** 跳转到「运行环境」页（MakeMKV 缺失/依赖引导）。 */
  onGoToDeps?: () => void;
  /** App 级只读环境探测结果（含 MakeMKV 状态/版本；用于缺失/过低引导）。 */
  probe: ProbeRow[] | null;
  probeBusy: boolean;
  /** 重新触发 `probe_environment`（只读探测；App 统一去重）。 */
  onRefreshProbe: () => void;
  /** 由顶层「光盘」中枢统一控制当前选中光驱或镜像模式（可选；不传则显示本组件自带选盘栏）。 */
  externalSource?: DiscRipExternalSource;
  sourceStart?: { title: string; hint: string; primaryAction?: ReactNode; more?: ReactNode };
  /** 探测到当前光驱实际为音乐 CD 时回调顶层切换至 CD 工作区。 */
  onDetectedAudioCd?: (drive: string) => void;
  /** 顶层 mpv 播放会话是否正在运行（保护已打开的章节菜单，不重复重启）。 */
  playerRunning?: boolean;
}

/* ─── R110：缩略图 UI 状态（标题行/队列/放大弹窗）──────────────────────── */

/** 单标题缩略图单元格状态（主图：单帧或三帧中的第一张）。 */
interface TitleThumbFrameState {
  status: "loading" | "ready" | "error";
  dataUrl?: string;
  error?: string;
  /** 抽帧位置（秒）。 */
  position?: number;
  /** 是否命中磁盘缓存。 */
  cached?: boolean;
  frames?: TitleThumbModalState["frames"];
  similarity?: TitleThumbSimilarity;
}

/** 三帧相似度仅作预览提示。 */
interface TitleThumbSimilarity {
  /** 三帧是否几乎一致。 */
  suspected: boolean;
  /** 两两 dHash 汉明距离最大值。 */
  maxHamming: number;
  /** 参与比较的帧数。 */
  frames: number;
}

/** 缩略图队列状态（进度/暂停/取消）。 */
interface ThumbnailQueueState {
  state: "idle" | "running" | "paused" | "done" | "cancelled" | "error";
  total: number;
  done: number;
  message: string | null;
}

/** 缩略图放大/重抽弹窗状态。 */
interface TitleThumbModalState {
  titleId: number;
  /** 当前选中的重抽时间点预设。 */
  preset: TitleThumbnailPreset;
  /** 当前展示的主图（null = 尚未生成）。 */
  dataUrl: string | null;
  /** 主图位置（秒；null = 未知）。 */
  position: number | null;
  /** 该标题已有的全部帧（三帧检测/重抽后）。 */
  frames: Array<{ dataUrl: string; position: number }>;
  similarity: TitleThumbSimilarity | null;
  error: string | null;
  loading: boolean;
}

const THUMBNAILS_STORAGE_KEY = "blushift.bdrip.thumbnailsEnabled";

function readThumbnailsEnabled(): boolean {
  try {
    const raw = window.localStorage.getItem(THUMBNAILS_STORAGE_KEY);
    if (raw === null) return true; // 默认开
    return raw === "1";
  } catch {
    return true;
  }
}

const OUTPUT_DIR_STORAGE_KEY = "blushift.bdrip.outputDir";

/** ISO 来源「浏览…」的系统文件选择器过滤器（空扩展名项 = 所有文件兜底）。 */
const ISO_FILE_FILTERS: DialogFilter[] = [
  { get name() { return tr("ISO 镜像 (*.iso)"); }, extensions: ["iso"] },
  { get name() { return tr("所有文件"); }, extensions: [] },
];

/**
 * 最近结果的状态（R65）：优先 `result.status`；旧状态缺失时按 `ok`/取消码兜底推断，
 * 保证页面重挂/旧任务快照也不会把「部分完成」误显示成「抓取失败」。
 */
function effectiveResultStatus(last: BdRipLastJobDto): BdRipResultStatus {
  const status = last.result?.status as BdRipResultStatus | undefined;
  if (
    status === "success" ||
    status === "partial" ||
    status === "failed" ||
    status === "cancelled"
  ) {
    return status;
  }
  if (last.ok) return "success";
  if (last.error?.code === "MAKEMKV_CANCELLED") return "cancelled";
  return "failed";
}

/** 终态阶段徽标样式（R65：partial/取消是 warning，不是失败）。 */
function terminalPhaseBadgeClass(phase: string): "ok" | "warn" | "error" {
  if (phase === "done") return "ok";
  if (phase === "partial" || phase === "cancelled") return "warn";
  return "error";
}

/** 单标题行的选择状态文案（复选框 title 用）。 */
function describeTitleForSelection(title: {
  id: number;
  durationLabel: string;
  sizeString: string | null;
  suspectedFake: boolean;
}): string {
  const size = title.sizeString !== null ? ` · ${title.sizeString}` : "";
  const fake = title.suspectedFake ? tr(" · 疑似假轨道（默认未选）") : "";
  return tr("标题 #{0} · {1}{2}{3}", title.id, title.durationLabel, size, fake);
}

/* ─── A0 档案盒：抓取终态 → ArchiveRecordInput 的纯映射 ─────────────────── */

/** MakeMKV robot source（`disc:0` / `iso:…` / `file:…` / `dev:F:`）→ 来源种类。 */
function archiveSourceKindFromRobotSource(source: string): "disc" | "iso" | "file" | "dev" {
  if (source.startsWith("iso:")) return "iso";
  if (source.startsWith("file:")) return "file";
  if (source.startsWith("dev:")) return "dev";
  return "disc";
}

/** 物理光盘返回 null；ISO/目录/设备来源返回其路径。 */
function archiveSourcePathFromRobotSource(source: string): string | null {
  const kind = archiveSourceKindFromRobotSource(source);
  if (kind === "disc") return null;
  return source.slice(source.indexOf(":") + 1);
}

/** 探测作用域键：物理盘按盘符；ISO/目录按来源路径（与 discProbeState 同口径）。 */
function archiveProbeScopeKey(last: { drive: string | null; source: string }): string {
  if (last.drive !== null && last.drive !== "") {
    return driveScopeKey(last.drive) ?? `disc:${last.drive}`;
  }
  const kind = archiveSourceKindFromRobotSource(last.source);
  const path = archiveSourcePathFromRobotSource(last.source) ?? last.source;
  return sourceScopeKey({ sourceKind: kind, drive: "", sourceValue: path });
}

/** MakeMKV 媒体类型 + UHD 判定 → 档案盒光盘类型（无探测结果时 unknown，不猜）。 */
function archiveKindFromProbe(titles: DiscTitlesDto | null): ArchiveDiscKind {
  if (titles === null) return "unknown";
  switch (titles.disc.mediaKind) {
    case "blu_ray":
      return looksLikeUhd(titles.titles) ? "uhdBluRay" : "bd";
    case "dvd":
      return "dvd";
    case "cd":
      return "cd";
    default:
      return "unknown";
  }
}

/** 默认档案标题：卷标 → 输出目录名；都没有用「未命名光盘」（不伪造片名）。 */
function archiveTitleFromProbe(titles: DiscTitlesDto | null, outputDir: string): string {
  const volumeLabel = titles?.disc.name?.trim();
  if (volumeLabel !== undefined && volumeLabel !== "") return volumeLabel;
  const parts = outputDir.split(/[\\/]/).filter((part) => part.length > 0);
  const folder = parts.length > 0 ? parts[parts.length - 1] : "";
  return folder.length > 0 ? folder : tr("未命名光盘");
}

/** 标题表快照（只保留档案盒展示所需字段；后端另有 300 条上限）。 */
function archiveTitlesSnapshot(titles: DiscTitlesDto | null): ArchiveTitleDto[] {
  if (titles === null) return [];
  return titles.titles.map((title) => ({
    titleId: title.id,
    name: title.name,
    durationSeconds: title.durationSeconds,
    sizeBytes: title.sizeBytes,
    chapters: title.chapters,
    sourceMpls: title.sourceMpls,
    suspectedFake: title.suspectedFake,
  }));
}

/**
 * A0 终态落库的有限重试配置：
 * - 一次终态事件最多尝试 3 次（首次 + 2 次退避），避免瞬时 IPC/快照时序失败直接丢记录；
 * - 同一 jobId 的累计尝试次数跨重复终态事件共享上限，失败后不会无限重试；
 * - 只有 `archive_record` 成功（含后端 jobId 幂等命中）才把 jobId 视为已记录。
 */
const ARCHIVE_RECORD_MAX_ATTEMPTS = 3;
const ARCHIVE_RECORD_RETRY_DELAYS_MS: readonly number[] = [800, 1_600];
const ARCHIVE_RECORD_FAILURE_HINT = "任务结果不受影响，但本次档案记录未保存。";


/**
 * R109：当前预览会话（应用级 mpv 单例；同时间只允许一个预览）。
 *
 * `pid` 用于轮询/事件判定「mpv 是否已退出」；`occupiedDrive` 为预览占用播放租约的物理
 * 光驱盘符（ISO/BDMV 目录为 null，不占设备租约，释放由后端播放会话负责）。
 */
interface TitlePreviewSession {
  titleId: number;
  pid: number;
  url: string;
  occupiedDrive: string | null;
}

/** 预览启动/停止中的忙碌态（按标题 id 标记，按钮展示「启动中…」）。 */
interface TitlePreviewBusy {
  kind: "starting" | "stopping";
  titleId: number | null;
}

/** 面板内复制按钮（路径/错误原文/workaround）。 */
function CopyButton({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    [],
  );
  return (
    <button
      type="button"
      className="btn small ghost"
      aria-label={tr("复制{0}", label)}
      title={tr("复制{0}", label)}
      onClick={() => {
        void copyText(text).then((ok) => {
          setCopied(ok);
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            timerRef.current = null;
            setCopied(false);
          }, 1500);
        });
      }}
    >
      {copied ? tr("已复制") : tr("复制")}
    </button>
  );
}

/** 只有拿到实际画面时才为缩略图留出 160×90 的空间。 */
function TitleThumbnailCell({
  title,
  state,
  enabled,
  capable,
  similarity,
  frameCount,
  onOpen,
}: {
  title: BdTitleDto;
  state: TitleThumbFrameState | undefined;
  enabled: boolean;
  /** 是否可以安全映射 mpv playlist（蓝光缺 sourceMpls 时不可）。 */
  capable: boolean;
  similarity: TitleThumbSimilarity | null;
  frameCount: number;
  onOpen: () => void;
}) {
  if (!enabled || !capable) {
    return <span className="muted" title={enabled ? tr("缺少播放列表，无法预览") : tr("缩略图已关闭")}>
      {enabled ? tr("无法预览") : tr("已关闭")}
    </span>;
  }
  const label = titleNameLabel(title);
  if (state?.status === "loading") {
    return (
      <div className="thumb-frame-loading" role="status" aria-label={tr("标题 {0} 缩略图生成中", title.id)}>
        <span className="thumb-spinner" aria-hidden="true" />
        <span className="thumb-hint">{tr("生成中…")}</span>
      </div>
    );
  }
  if (state?.status === "error") {
    return (
      <button
        type="button"
        className="btn small ghost thumb-frame-error"
        title={state.error ?? tr("缩略图生成失败，点击查看或重试")}
        aria-label={tr("标题 {0} 缩略图生成失败，点击查看错误并重试", title.id)}
        onClick={onOpen}
      >
        {tr("重试截图")}
      </button>
    );
  }
  if (state?.status === "ready" && state.dataUrl !== undefined) {
    return (
      <button
        type="button"
        className="thumb-frame thumb-frame-ready"
        title={tr("{0} · 点击放大或重新抽帧", label)}
        aria-label={tr("标题 {0} 缩略图，点击放大或重新抽帧", title.id)}
        onClick={onOpen}
      >
        <img src={state.dataUrl} alt={tr("标题 {0} 画面", title.id)} loading="lazy" />
        <span className="thumb-badges">
          {state.cached === true && <span className="thumb-badge cached">{tr("缓存")}</span>}
          {frameCount > 1 && <span className="thumb-badge neutral">{tr("{0} 帧", frameCount)}</span>}
          {similarity?.suspected === true && (
            <span className="thumb-badge neutral" title={tr("抽取的三个画面相似，请预览确认")}>
              {tr("画面相似")}
            </span>
          )}
        </span>
      </button>
    );
  }
  return (
    <button
      type="button"
      className="btn small ghost thumb-frame-empty"
      title={tr("为「{0}」选择截图时间点", label)}
      aria-label={tr("标题 {0}：选择画面并生成缩略图", title.id)}
      onClick={onOpen}
    >
      {tr("选择画面")}
    </button>
  );
}

/** R110：缩略图放大/重新抽帧弹窗（单帧预设 + 三帧检测 + 相似度结论）。 */
function TitleThumbnailModal({
  modal,
  title,
  mediaKind,
  blocked,
  optical,
  onCancel,
  onClose,
  onPresetChange,
  onRerun,
  onDismissError,
}: {
  modal: TitleThumbModalState;
  title: BdTitleDto | null;
  mediaKind: string | null;
  blocked: boolean;
  optical: boolean;
  onCancel: () => void;
  onClose: () => void;
  onPresetChange: (preset: TitleThumbnailPreset) => void;
  onRerun: (mode: "single" | "three") => void;
  onDismissError: () => void;
}) {
  const capable = title !== null && isThumbnailCapableTitle(title, mediaKind ?? "unknown");
  const selectedSeconds =
    title !== null ? thumbnailPresetSeconds(modal.preset, title.durationSeconds) : null;
  const busy = modal.loading;
  const modalRef = useRef<HTMLDivElement | null>(null);
  const returnFocusRef = useRef<HTMLElement | null>(null);

  // 基础焦点管理：打开时聚焦弹窗、关闭时归还焦点；Escape 关闭（不打断进行中的抽帧请求）。
  useEffect(() => {
    returnFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    modalRef.current?.focus();
    return () => {
      returnFocusRef.current?.focus();
      returnFocusRef.current = null;
    };
  }, []);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  return (
    <div className="modal-backdrop" role="presentation">
      <div
        ref={modalRef}
        className="modal-card thumb-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="bdrip-thumb-modal-title"
        tabIndex={-1}
      >
        <div className="thumb-modal-head">
          <h2 id="bdrip-thumb-modal-title" className="modal-title">
            {tr("标题 #{0} · 预览", modal.titleId)}
          </h2>
          <button
            type="button"
            className="icon-close"
            onClick={onClose}
            aria-label={tr("关闭缩略图弹窗")}
            title={tr("关闭")}
          >
            ×
          </button>
        </div>
        <div className="thumb-modal-stage">
          {modal.dataUrl !== null ? (
            <img src={modal.dataUrl} alt={tr("标题 {0} 放大的画面", modal.titleId)} />
          ) : busy ? (
            <div className="thumb-frame-loading" role="status">
              <span className="thumb-spinner" aria-hidden="true" />
              <span className="thumb-hint">{tr("正在抽帧…")}</span>
            </div>
          ) : (
            <div className="empty-state">{tr("尚未生成缩略图，请选择时间点后点击「重新抽帧」。")}</div>
          )}
          <div className="thumb-modal-meta">
            {modal.position !== null
              ? tr("当前画面位置 {0}", formatElapsedMs(modal.position * 1000))
              : tr("位置未知")}
            {modal.frames.length > 1 ? tr(" · 已抽 {0} 帧", modal.frames.length) : ""}
            {!capable ? tr(" · 该标题缺少播放列表，无法抽帧") : ""}
          </div>
        </div>
        {modal.similarity !== null && modal.similarity.suspected && (
          <div className="hint-line" role="note">
            {tr("抽取的三个画面相似，请预览确认。")}
          </div>
        )}
        {modal.similarity !== null && !modal.similarity.suspected && modal.frames.length > 1 && (
          <div className="hint-line" role="note">
            {tr("抽取的三个画面有差异。")}
          </div>
        )}
        {modal.error !== null && (
          <ErrorNote
            title={tr("缩略图操作失败")}
            message={modal.error}
            hint={describeThumbnailError(modal.error) ?? undefined}
            onDismiss={onDismissError}
          />
        )}
        {modal.frames.length > 1 && (
          <div className="thumb-modal-frames">
            {modal.frames.map((frame) => (
              <figure key={frame.position}>
                <img src={frame.dataUrl} alt={tr("标题 {0} 第 {1} 秒画面", modal.titleId, frame.position)} />
                <figcaption>{formatElapsedMs(frame.position * 1000)}</figcaption>
              </figure>
            ))}
          </div>
        )}
        <div className="actions thumb-modal-actions">
          <label className="check-row" style={{ alignItems: "center" }}>
            {tr("时间点")}
            <select
              className="select"
              value={modal.preset}
              disabled={busy}
              onChange={(event) => onPresetChange(event.target.value as TitleThumbnailPreset)}
            >
              {THUMBNAIL_PRESETS.map((spec) => {
                const seconds = title !== null ? thumbnailPresetSeconds(spec.id, title.durationSeconds) : null;
                const unavailable = spec.seconds === null && seconds === null;
                return (
                  <option key={spec.id} value={spec.id} disabled={unavailable} title={spec.hint}>
                    {spec.label}
                    {seconds !== null ? `（${formatElapsedMs(seconds * 1000)}）` : ""}
                    {unavailable ? tr("（需时长）") : ""}
                  </option>
                );
              })}
            </select>
          </label>
          <button
            type="button"
            className="btn primary"
            disabled={!capable || blocked || busy || selectedSeconds === null}
            onClick={() => onRerun("single")}
            title={tr("按所选时间点抽帧")}
          >
            {busy ? tr("抽帧中…") : tr("重新抽帧")}
          </button>
          <button
            type="button"
            className="btn"
            disabled={!capable || blocked || busy || title === null || suspiciousFrameSeconds(title.durationSeconds).length === 0}
            onClick={() => onRerun("three")}
            title={tr("比较三个时间点的画面")}
          >
            {tr("三帧检测")}
          </button>
          {busy && <button type="button" className="btn danger" onClick={onCancel}>{tr("取消抽帧")}</button>}
          <button type="button" className="btn ghost" onClick={onClose}>
            {tr("关闭")}
          </button>
        </div>
        {optical && <div className="muted">{tr("生成新图期间会占用光驱。")}</div>}
      </div>
    </div>
  );
}

/** 从错误 DTO 还原 HK 横幅所需状态（HK 异常失败时展示指引）。 */
function hkFromError(error: NonNullable<BdRipLastJobDto["error"]>): BdHkDownloadDto {
  return {
    attempted: true,
    failed: false,
    stalled: error.hkStalled,
    stallSeen: error.hkStalled,
    downloading: false,
    silentSeconds: null,
    message: error.message,
    guidance: error.guidance,
    workaroundHosts: error.workaroundHosts,
  };
}

/** 在多个 HK 状态里取最严重的一个（stalled > failed > downloading）。 */
function strongestHk(
  ...candidates: Array<BdHkDownloadDto | null | undefined>
): BdHkDownloadDto | null {
  const list = candidates.filter((item): item is BdHkDownloadDto => item !== null && item !== undefined);
  return (
    list.find((item) => item.stalled) ??
    list.find((item) => item.failed) ??
    list.find((item) => item.downloading) ??
    null
  );
}

/**
 * 「抓取」页（R58：BD/DVD → MakeMKV）。
 *
 * 流程：工具/光驱就绪 → 探测标题（真实 `makemkvcon info`，只读）→（可选）逐标题「预览」→
 * 勾选标题/输出目录 → 开始抓取（监听 `bdrip://event`）→ 取消 → 结果（产物/警告/HK）。
 *
 * R109：标题行「预览」复用应用级 mpv 会话（`player_start`/`player_status`/`player_stop`）
 * 以窗口模式直接播放单个标题（`bd://mpls/<N>` / `dvd://<titleId>`）；物理光盘会临时占用
 * 该盘播放租约，mpv 退出或 `player_stop` 后由后端自动释放；无 `sourceMpls` 且非 DVD 的
 * 标题不提供预览（不猜）。预览与抓取的租约冲突仍走既有「先停止播放并继续」确认。
 *
 * 安全/诚实边界：
 * - 首次进入只枚举盘符（`disc_list_drives` 只读）；标题探测仅在用户点击时执行；
 * - 同盘播放/抓取互斥由后端设备租约保证（`[DRIVE_BUSY]`），本页给出「先停止播放并继续」；
 * - 时长/大小/章节/假轨道标记全部来自后端，缺失显示「未知」，**不伪造**；
 * - HK 异常只展示手动 workaround 指引：应用不会自行修改 hosts/网络设置；
 * - 事件监听卸载时 unlisten；旧任务迟到事件按 jobId 过滤。
 */
export function DiscRipPanel({
  onGoToDeps,
  probe,
  probeBusy,
  onRefreshProbe,
  externalSource,
  sourceStart,
  onDetectedAudioCd,
  playerRunning = false,
}: DiscRipPanelProps) {
  const toast = useToast();
  const { can, features, isWebUi, smbBaseUrl } = useHostCapabilities();
  const canOpenOutputDir = can("open_output_dir");
  const canRecordArchive = !isWebUi && can("archive_record");
  const showExternalPlay = isWebUi || smbBaseUrl.trim() !== "";
  const globalMonitor = useOptionalGlobalTaskMonitor();
  const noteBdRipJob = globalMonitor?.noteBdRipJob;
  const [closedList, setClosedList] = useState<DiscTitlesDto | null>(null);
  const [expandedTitle, setExpandedTitle] = useState<BdTitleDto | null>(null);
  const [toolsFor, setToolsFor] = useState<DiscProbeScopeKey | null>(null);
  const [exportMode, setExportMode] = useState<"mkv" | "backup">("mkv");
  const [backupDecrypt, setBackupDecrypt] = useState(true);
  const [showAdvRipOpts, setShowAdvRipOpts] = useState(false);
  const [showEngineCards, setShowEngineCards] = useState(false);
  /**
   * D1：抓取页的 MakeMKV 全局默认参数只做**只读摘要**（唯一可写实例在「高级」页的
   * MakeMkvToolsPanel）。展开时才读一次 `makemkv_cli_settings_get`，本页不再挂载
   * 第二个可写卡片（避免静态 DOM id 冲突与两份快照互相覆盖）。
   */
  const [makeMkvDefaults, setMakeMkvDefaults] = useState<{
    settings: MakemkvCliSettings;
    settingsPath: string;
    warning: string | null;
  } | null>(null);
  const [makeMkvDefaultsBusy, setMakeMkvDefaultsBusy] = useState(false);
  const [makeMkvDefaultsError, setMakeMkvDefaultsError] = useState<string | null>(null);
  const [menuPlayBusy, setMenuPlayBusy] = useState(false);
  const [libmmbdDeployBusy, setLibmmbdDeployBusy] = useState(false);
  // R109：应用级播放会话（预览复用同一个 mpv 单例；pid 记入事件订阅以便过滤旧会话迟到事件）。
  const {
    noteSessionPid,
    beginSessionStart,
    endSessionStart,
    latest: playerEventTick,
  } = usePlayerEventsContext();
  const mountedRef = useRef(true);
  // R75：MakeMKV 缺失/过低时在页面顶部给官方获取入口（不下载/不静默安装）。
  const makemkvLinksQuery = useVendorLinks();
  const openVendorLinkForUi = useVendorLinkOpen();
  const showMakemkvGuide = shouldGuideMakemkvInstall(probe);
  const makemkvLinks = findVendorLinks(makemkvLinksQuery.links, "makemkv");
  // 进入抓取页时若还没有探测结果，自动触发一次只读探测（App 侧去重；不访问光驱）。
  const autoProbeRequestedRef = useRef(false);
  useEffect(() => {
    if (autoProbeRequestedRef.current) return;
    autoProbeRequestedRef.current = true;
    if (probe === null && !probeBusy) onRefreshProbe();
  }, [probe, probeBusy, onRefreshProbe]);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  /**
   * D1：只在「参数与档位 → MakeMKV 全局参数」展开时读取一次**只读摘要**；
   * 唯一可写实例在「高级」页 MakeMkvToolsPanel，本页不保存/不覆盖设置。
   */
  useEffect(() => {
    if (!showAdvRipOpts || !showEngineCards) return;
    let cancelled = false;
    setMakeMkvDefaultsBusy(true);
    setMakeMkvDefaultsError(null);
    makemkvCliSettingsGet()
      .then((result) => {
        if (cancelled) return;
        setMakeMkvDefaults({
          settings: result.settings,
          settingsPath: result.settingsPath,
          warning: result.warning,
        });
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setMakeMkvDefaultsError(toErrorMessage(error));
      })
      .finally(() => {
        if (cancelled) return;
        setMakeMkvDefaultsBusy(false);
      });
    return () => {
      cancelled = true;
    };
  }, [showAdvRipOpts, showEngineCards]);
  const { latest: discEvent } = useDiscEventsContext();
  // R78 + D8：每盘设备租约。应用内由 GlobalTaskMonitorProvider 单例每 2s 轮询一次，
  // 本页直接消费同一快照（不再自带 2s/10s 第二路轮询）；仅当组件脱离 Provider 时
  // useSharedDriveLeases 才启用内部可选 fallback，两种模式互斥、绝不并行双轮询。
  const { leases, byDrive: leasesByDrive, refresh: refreshLeases } =
    useSharedDriveLeases(discEvent?.seq);
  // R87/R109：蓝光/UHD 的 AACS 解密依赖 LibMMBD 解密桥（与「播放菜单」同一路径）；
  // 预览不猜测状态：probe 为 null 时只提示「未知，去「运行环境」页探测/部署」。
  const libmmbd = libmmbdAvailability(probe);

  // ─── 光驱 / 标题列表（R124：按光驱多槽位并行，各自保存状态）──────────
  const [ownDrives, setDrives] = useState<DriveSummary[] | null>(null);
  const hasSharedDrives = externalSource?.drives !== undefined;
  const drives = hasSharedDrives ? externalSource.drives ?? null : ownDrives;
  const [drivesError, setDrivesError] = useState<string | null>(null);
  /**
   * D12：当前光驱来自全应用唯一 store（OpticalHub 槽位 / 硬件页 / CD 页 / 高级页共用）；
   * 本页不再保留第二份 `drive` state。`externalSource` 仍用于区分镜像/目录槽位。
   */
  const selectedDrive = useSelectedDrive();
  const drive = selectedDrive ?? "";
  // R81：来源扩展（iso / BDMV 文件夹 / dev 设备与光盘切换；非 disc 用 sourceValue）。
  // 与光盘页（OpticalHub）的「本地镜像 / 视频」播放输入共享同一个本地来源 store：
  // 两处输入读写同一份 { kind, value }，切槽位/切光驱不再清空另一侧。
  const sharedLocalSource = useLocalMediaSource();
  /** 共享来源映射到抓取侧种类（`bdmv`/`file` → `file`；`disc`/空 → null，不猜）。 */
  const sharedRipKind = localKindToDiscRipKind(sharedLocalSource.kind);
  /** 是否展示物理光盘来源（盘符/租约语义由 OpticalHub 槽位与 externalSource 驱动）。 */
  const [discMode, setDiscMode] = useState<boolean>(() =>
    externalSource === undefined
      ? sharedRipKind === null
      : externalSource.mode === "disc",
  );
  /** 当前来源种类：物理光盘固定 disc；本地来源由共享 store 种类映射（缺失时回落到 iso 空输入）。 */
  const sourceKind: BdSourceKind = discMode ? "disc" : (sharedRipKind ?? "iso");
  /** 非光盘来源值：直接来自共享 store（不再保留第二份 state，两处显示同一值）。 */
  const sourceValue: string = discMode ? "" : sharedLocalSource.value;
  /** 上一次已由本侧写入/消费的共享来源（区分本侧写入与另一侧写入，避免重复清理）。 */
  const sharedSourceSeenRef = useRef<LocalMediaSource>(sharedLocalSource);
  /**
   * 本侧来源值写入口：同步到共享 store 并记录已见快照（避免同步 effect 把本侧写入
   * 当成「另一侧切换来源」重复停预览/清缩略图）。物理光盘不写入共享来源。
   */
  const writeSharedSourceValue = useCallback((kind: BdSourceKind, value: string) => {
    if (kind === "disc") return;
    sharedSourceSeenRef.current = {
      kind: discRipKindToLocalKind(kind),
      value,
      updatedAt: Date.now(),
    };
    setLocalMediaSource(discRipKindToLocalKind(kind), value);
  }, []);
  /**
   * R124：按来源作用域隔离的探测/标题状态（`disc:F`、`disc:G`、`iso:<path>`…）。
   *
   * 切换光驱只切换「当前展示作用域」，**不丢**另一盘正在跑的探测进度、已探测标题、选择与
   * 错误；同一光驱同时只允许一个探测由后端 `[MAKEMKV_PROBE_BUSY]` 保证。
   */
  const [probeStates, dispatchProbe] = useReducer(
    discProbeSnapshotReducer,
    {} as DiscProbeStateByScope,
  );
  const taskSnapshotRevisionRef = useRef(0);
  const scopeKey = useMemo(
    () => sourceScopeKey({ sourceKind, drive, sourceValue }),
    [sourceKind, drive, sourceValue],
  );
  const scopeState = getDiscProbeScope(probeStates, scopeKey);
  const titles = scopeState.titles;
  const titlesBusy = scopeState.status === "probing";
  const titlesError = scopeState.error;
  const selected = scopeState.selected;
  const probedAt = scopeState.probedAt === null ? null : new Date(scopeState.probedAt);
  const probeNotice = scopeState.notice;
  const probePhase = scopeState.phase;
  const probeMessage = scopeState.message;
  const probeHk = scopeState.hk;
  /** 当前作用域探测开始时间（epoch ms；「探测中… 已 N 秒」本地计时）。 */
  const probeStartedAt = scopeState.startedAt;
  /** 作用域键/状态最新值引用（事件回调/异步命令跨 await 读取，避免闭包过期）。 */
  const scopeKeyRef = useRef<DiscProbeScopeKey>(scopeKey);
  scopeKeyRef.current = scopeKey;
  const probeStatesRef = useRef<DiscProbeStateByScope>(probeStates);
  probeStatesRef.current = probeStates;

  // ─── R109：标题预览（▶ 预览 / ■ 停止；复用应用级 mpv 会话，窗口模式）─────
  const [preview, setPreview] = useState<TitlePreviewSession | null>(null);
  const [previewBusy, setPreviewBusy] = useState<TitlePreviewBusy | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewNotice, setPreviewNotice] = useState<string | null>(null);
  const previewRef = useRef<TitlePreviewSession | null>(null);
  const previewBusyRef = useRef<TitlePreviewBusy | null>(null);
  /**
   * 预览操作序号：启动/停止/切来源/卸载都会递增；在途 `playerStart` 返回后若序号已变化，
   * 说明本次预览已作废（切盘/切来源/离开页面），立即 `playerStop` 回收刚启动的会话。
   */
  const previewOpSeqRef = useRef(0);

  const applyPreview = useCallback((session: TitlePreviewSession | null) => {
    previewRef.current = session;
    setPreview(session);
  }, []);

  const setPreviewBusySync = useCallback((busy: TitlePreviewBusy | null) => {
    previewBusyRef.current = busy;
    setPreviewBusy(busy);
  }, []);

  /** 只清本地预览态（租约由后端播放会话负责，这里不重复 playerStop）。 */
  const clearPreviewLocal = useCallback(
    (notice?: string) => {
      applyPreview(null);
      setPreviewBusySync(null);
      if (notice !== undefined) setPreviewNotice(notice);
    },
    [applyPreview, setPreviewBusySync],
  );

  /**
   * 停止预览（`player_stop`；幂等）。返回后清本地态并刷新租约快照。
   *
   * 租约释放：后端 `player_stop` 释放播放租约；mpv 自主退出（用户关窗）由后端 `on_exit`
   * 自动释放（`player.rs` 的会话退出回调）——因此停止失败/跳过也不会泄漏租约。
   */
  const stopPreview = useCallback(
    async (options?: { notice?: string; toastStop?: boolean }) => {
      const opSeq = ++previewOpSeqRef.current;
      const current = previewRef.current;
      const starting = previewBusyRef.current?.kind === "starting";
      if (current === null && !starting) return;
      if (current !== null) {
        setPreviewBusySync({ kind: "stopping", titleId: current.titleId });
      }
      let failure: string | null = null;
      try {
        await playerStop();
      } catch (error) {
        failure = toErrorMessage(error);
      }
      if (opSeq !== previewOpSeqRef.current) return; // 已被更新的操作接管
      clearPreviewLocal(failure === null ? options?.notice : undefined);
      if (failure !== null) {
        setPreviewError(failure);
        toast.pushError(tr("停止预览失败"), failure, describeTitlePreviewError(failure) ?? undefined, "user");
        return;
      }
      void refreshLeases();
      if (options?.toastStop === true) {
        toast.push({
          source: "user",
          kind: "info",
          title: tr("预览已停止"),
          message: tr("播放已停止，光驱已释放。"),
        });
      }
    },
    [clearPreviewLocal, refreshLeases, setPreviewBusySync, toast],
  );

  /** 切换光驱/来源前的统一停止（无预览时零成本 no-op）。 */
  const stopPreviewForSwitch = useCallback(
    (reason: string) => {
      void stopPreview({ notice: tr("{0}：预览已停止，光驱已释放。", reason) });
    },
    [stopPreview],
  );

  // 卸载（切页）时作废在途启动并停止预览；只调用后端命令，不更新已卸载组件的 state。
  useEffect(() => {
    return () => {
      previewOpSeqRef.current += 1;
      const current = previewRef.current;
      previewRef.current = null;
      if (current !== null) {
        // 尽力而为：即使该命令失败，mpv 自主退出路径仍由后端 on_exit 释放租约。
        void playerStop().catch(() => {});
      }
    };
  }, []);

  // R61/R124：探测实时事件（`discprobe://event`）按 `probeId` + `drive` 路由到对应光驱状态；
  // 当前光驱显示「探测中… 已 N 秒」，其它光驱探测在下方「另一盘探测中」卡片展示。
  /** probeId → 作用域键（事件无 drive 时仍能回到同一次探测）。 */
  const probeIdKeyRef = useRef<Map<string, DiscProbeScopeKey>>(new Map());
  /** 最近一次开始、尚未绑定 probeId 的作用域（ISO/目录自动来源兜底）。 */
  const pendingScopeRef = useRef<DiscProbeScopeKey | null>(null);
  const handleProbeEvent = useCallback((incoming: DiscProbeEventDto) => {
    const key = routeProbeEventKey(incoming, {
      probeIdToKey: probeIdKeyRef.current,
      fallbackKey: scopeKeyRef.current,
      pendingKey: pendingScopeRef.current,
    });
    if (key === null) return;
    probeIdKeyRef.current.set(incoming.probeId, key);
    if (pendingScopeRef.current === key) pendingScopeRef.current = null;
    dispatchProbe({ type: "event", key, event: incoming, now: Date.now() });
  }, []);
  const { listenError: probeListenError } = useDiscProbeProgress(handleProbeEvent);
  const [probeCancelBusy, setProbeCancelBusy] = useState(false);
  /**
   * 页面重挂/首次进入：按后端 `disc_probe_status` 恢复仍在跑的探测（可多个光驱）。
   *
   * 只读内存状态，不访问设备；恢复后切到对应光驱即可看到「另一盘探测中」进度。
   */
  const applyProbeStatus = useCallback((status: DiscProbeStatusDto, requestedAt: number, recover: boolean) => {
    const probes: Array<{ key: DiscProbeScopeKey; probe: DiscProbeStatusDto["probes"][number] }> = [];
    for (const probe of status.probes) {
      const key = driveScopeKey(probe.drive) ?? probeIdKeyRef.current.get(probe.probeId);
      if (key === undefined) continue;
      probeIdKeyRef.current.set(probe.probeId, key);
      probes.push({ key, probe });
    }
    if (recover) dispatchProbe({ type: "webUiSnapshot", status: probes, requestedAt });
    else dispatchProbe({ type: "sync", probes, now: requestedAt });
  }, []);

  const syncProbeStatus = useCallback(async () => {
    const revision = taskSnapshotRevisionRef.current;
    try {
      const status = await discProbeStatus();
      if (!mountedRef.current || revision !== taskSnapshotRevisionRef.current) return;
      applyProbeStatus(status, Date.now(), false);
    } catch {
      // 状态读取失败不影响已有本地状态（只是少了重挂恢复）。
    }
  }, [applyProbeStatus]);

  // ─── R110：标题画面缩略图（单 mpv 会话抽帧；自动队列 + 三帧相似度 + 取消）───
  const canThumbnail = features.titleThumbnails && can("disc_title_thumbnails") && can("disc_title_thumbnail_cancel");
  const [thumbPreference, setThumbsEnabledState] = useState(readThumbnailsEnabled);
  const thumbsEnabled = canThumbnail && thumbPreference;
  const [thumbFrames, setThumbFrames] = useState<Record<number, TitleThumbFrameState>>({});
  const [thumbQueue, setThumbQueue] = useState<ThumbnailQueueState>({
    state: "idle",
    total: 0,
    done: 0,
    message: null,
  });
  // 弹窗只保存当前标题和预设，画面与判定始终来自同一批次的表格数据。
  const [thumbModal, setThumbModal] = useState<Pick<TitleThumbModalState, "titleId" | "preset"> | null>(null);
  const modalFrame = thumbModal ? thumbFrames[thumbModal.titleId] : undefined;
  const [thumbAutoReady, setThumbAutoReady] = useState<DiscTitlesDto | null>(null);
  const thumbAutoTried = useRef(new WeakSet<DiscTitlesDto>());
  // 同盘符弹出后重新插盘，旧探测结果即使迟到也没有资格恢复或写入预览图。
  const thumbDiscReads = useRef(new Map<DiscProbeScopeKey, symbol | DiscTitlesDto>());
  const thumbListRef = useRef<HTMLElement>(null);
  const thumbRequestRef = useRef<string | null>(null);
  const thumbBackgroundRef = useRef(false);
  /** 取消令牌（跨 await 检查；新批次/清理时递增世代使旧结果作废）。 */
  const thumbCancelRef = useRef(false);
  const thumbGenerationRef = useRef(0);
  const thumbInFlightRef = useRef(false);
  /** 当前批次 id（事件过滤；invoke 返回前为 null）。 */
  const thumbBatchIdRef = useRef<string | null>(null);
  const thumbTargetsRef = useRef(new Set<number>());

  const setThumbsEnabled = useCallback((value: boolean) => {
    setThumbsEnabledState(value);
    try {
      window.localStorage.setItem(THUMBNAILS_STORAGE_KEY, value ? "1" : "0");
    } catch {
      // localStorage 不可用（隐私模式）不影响功能，只是不记忆开关。
    }
  }, []);

  // 仅从已提交到当前列表的 DTO 建请求，避免探测完成时沿用上一次渲染的媒体类型。
  const thumbDrive = sourceKind === "disc" ? drive : "";
  const thumbDevice = sourceKind === "dev" ? (devDeviceLetter(sourceValue) ?? sourceValue) : thumbDrive;
  const thumbDriveKey = driveScopeKey(thumbDevice);
  const thumbDiscCurrent = !thumbDriveKey || (thumbDiscReads.current.get(thumbDriveKey) === titles &&
    !drives?.some((item) => item.drive === thumbDevice && item.mediaPresent === false));
  const thumbBase = useMemo(() => {
    if (!thumbsEnabled || !thumbDiscCurrent || !titles || titlesBusy || closedList === titles || exportMode !== "mkv") return null;
    if (sourceKind !== "disc") {
      const expected = expectedRobotSource(sourceKind, sourceValue);
      if (!expected || !robotSourceMatches(expected, titles.source)) return null;
    }
    return thumbnailBase(titles, sourceKind, thumbDrive, sourceValue);
  }, [thumbsEnabled, thumbDiscCurrent, titles, titlesBusy, closedList, exportMode, sourceKind, thumbDrive, sourceValue]);

  // 进度事件可先显示单张预览。只有当前请求的最终返回值可用于多帧比对。
  const finishThumbnails = useCallback(async (
    items: TitleThumbnailItemRequest[],
    frames: TitleThumbnailFrameDto[],
    generation: number,
    cancelled: boolean,
  ) => {
    const byTitle = new Map<number, TitleThumbnailFrameDto[]>();
    for (const frame of frames) {
      const group = byTitle.get(frame.titleId) ?? [];
      group.push(frame);
      byTitle.set(frame.titleId, group);
    }
    const updates: Record<number, TitleThumbFrameState> = {};
    for (const { titleId, positionsSeconds } of items) {
      if (generation !== thumbGenerationRef.current) return;
      const group = byTitle.get(titleId);
      if (!group) continue;
      const images = group
        .filter((frame) => frame.error === null && frame.dataUrl !== null)
        .sort((a, b) => a.positionSeconds - b.positionSeconds);
      const error = group.find((frame) => frame.error !== null)?.error ?? undefined;
      const first = images[0];
      if (!first) {
        updates[titleId] = { status: "error", error: error ?? tr("没有可用画面") };
        continue;
      }
      const samples = images.map((frame) => ({ dataUrl: frame.dataUrl!, position: frame.positionSeconds }));
      const complete = !cancelled && !error && positionsSeconds?.length === 3 &&
        samples.length === 3 && samples.every(({ position }) => positionsSeconds.includes(position));
      const comparison = complete ? await compareThumbnailFrames(samples) : null;
      updates[titleId] = {
        status: "ready", error, cached: first.cached, frames: samples,
        dataUrl: samples[0].dataUrl, position: samples[0].position,
        similarity: comparison ? {
          suspected: comparison.similar, frames: comparison.frames, maxHamming: comparison.maxHamming,
        } : undefined,
      };
    }
    if (generation === thumbGenerationRef.current) {
      setThumbFrames((prev) => ({ ...prev, ...updates }));
    }
  }, []);

  const { onEvent: onThumbnailProgress } = useMemo(() => {
    const handler = (event: {
      requestId?: string | null;
      batchId: string;
      index: number;
      total: number;
      frame: TitleThumbnailFrameDto;
    }) => {
      if (!thumbInFlightRef.current || thumbCancelRef.current || !thumbTargetsRef.current.has(event.frame.titleId)) return;
      if (!thumbRequestRef.current || event.requestId !== thumbRequestRef.current) return;
      const expectedBatch = thumbBatchIdRef.current;
      if (expectedBatch !== null && event.batchId !== expectedBatch) return;
      if (expectedBatch === null) thumbBatchIdRef.current = event.batchId;
      const { dataUrl, titleId, positionSeconds, cached, error } = event.frame;
      if (dataUrl && !error) {
        setThumbFrames((prev) => prev[titleId]?.status !== "loading" ? prev : {
          ...prev,
          [titleId]: { status: "ready", dataUrl, position: positionSeconds, cached },
        });
      }
      setThumbQueue((prev) =>
        prev.state === "running" || prev.state === "paused"
          ? { ...prev, state: "running", total: event.total, done: event.index, message: null }
          : prev,
      );
    };
    return { onEvent: handler };
  }, []);
  const { listenError: thumbnailListenError } = useTitleThumbnailProgress(onThumbnailProgress);

  // 取消或返回部分结果时，没有对应帧的单元格应立即恢复为可点击状态。
  const clearPendingThumbnails = useCallback(() => {
    setThumbFrames((frames) => {
      if (!Object.values(frames).some((frame) => frame.status === "loading")) return frames;
      return Object.fromEntries(Object.entries(frames).filter(([, frame]) => frame.status !== "loading"));
    });
  }, []);

  /** 取消队列（可带提示）：递增世代让旧结果作废，并请求后端取消当前批次。 */
  const cancelThumbnailQueue = useCallback((message: string) => {
    thumbCancelRef.current = true;
    thumbGenerationRef.current += 1;
    thumbBatchIdRef.current = null;
    setThumbAutoReady(null);
    if (thumbRequestRef.current !== null) {
      thumbRequestRef.current = null;
      void discTitleThumbnailCancel().catch(() => {
        // 取消失败不阻断（批次自身超时/结束也会释放租约）。
      });
    }
    clearPendingThumbnails();
    setThumbQueue((prev) =>
      prev.state === "running" || prev.state === "paused"
        ? { ...prev, state: "cancelled", message }
        : prev,
    );
  }, [clearPendingThumbnails]);

  /** 清空缩略图队列与图像（换盘/换来源/弹盘/关闭功能时）。 */
  const resetThumbnails = useCallback(
    (message: string | null = null) => {
      cancelThumbnailQueue(message ?? tr("已清空"));
      thumbTargetsRef.current.clear();
      setThumbFrames({});
      setThumbQueue({ state: "idle", total: 0, done: 0, message });
      setThumbModal(null);
    },
    [cancelThumbnailQueue],
  );

  // 同种类的本地路径变更、开关、重读、返回列表和切盘都必须在绘制前清掉前一盘画面。
  useLayoutEffect(() => {
    resetThumbnails();
  }, [thumbBase, resetThumbnails]);

  /** 等待播放器空闲（R109 ▶ 预览/普通播放时暂停队列，避免同盘租约争用）。 */
  const waitForPlayerIdle = useCallback(async (generation: number): Promise<boolean> => {
    while (!thumbCancelRef.current && generation === thumbGenerationRef.current) {
      let busy = false;
      try {
        const status = await playerStatus();
        busy = status.running === true;
      } catch {
        busy = false;
      }
      if (generation !== thumbGenerationRef.current || thumbCancelRef.current) return false;
      if (!busy) return true;
      setThumbQueue((prev) =>
        prev.state === "paused" || prev.state === "running"
          ? {
              ...prev,
              state: "paused",
              message: tr("播放器使用中，缩略图生成已暂停，播放结束后自动继续…"),
            }
          : prev,
      );
      await new Promise((resolve) => window.setTimeout(resolve, 1500));
    }
    return false;
  }, []);

  /** 执行一批缩略图（一次后端调用 = 一个 mpv 会话；进度走事件）。 */
  const runThumbnailBatch = useCallback(
    async (
      items: TitleThumbnailItemRequest[],
      label: string,
      base: Omit<TitleThumbnailsRequest, "items">,
      background = false,
    ): Promise<boolean> => {
      if (items.length === 0) return false;
      if (thumbInFlightRef.current) return false;
      setThumbAutoReady(null);
      thumbBackgroundRef.current = background;
      const generation = thumbGenerationRef.current + 1;
      thumbGenerationRef.current = generation;
      thumbCancelRef.current = false;
      thumbInFlightRef.current = true;
      thumbBatchIdRef.current = null;
      const totalFrames = items.reduce((sum, item) => {
        const positions = item.positionsSeconds ?? [];
        return sum + Math.max(1, positions.length);
      }, 0);
      thumbTargetsRef.current = new Set(items.map((item) => item.titleId));
      setThumbFrames((prev) => {
        const next = { ...prev };
        for (const item of items) {
          next[item.titleId] = { status: "loading" };
        }
        return next;
      });
      setThumbQueue({ state: "running", total: totalFrames, done: 0, message: label });
      try {
        // R109 协同：预览/播放占用播放器时暂停（不启动第二个 mpv 抢同一光驱/来源）。
        if (!background && can("player_status") && !(await waitForPlayerIdle(generation))) return false;
        let attempt = 0;
        for (;;) {
          attempt += 1;
          try {
            if (generation !== thumbGenerationRef.current || thumbCancelRef.current) return false;
            const requestId = "thumb-" + crypto.getRandomValues(new Uint32Array(3)).join("-");
            thumbRequestRef.current = requestId;
            const result = await discTitleThumbnails({ ...base, items, requestId, background });
            thumbRequestRef.current = null;
            if (generation !== thumbGenerationRef.current) return false;
            thumbBatchIdRef.current = result.batchId;
            await finishThumbnails(items, result.frames, generation, result.cancelled);
            if (generation !== thumbGenerationRef.current) return false;
            clearPendingThumbnails();
            const failures = result.frames.filter((frame) => frame.error !== null).length;
            setThumbQueue({
              state: result.cancelled ? (background ? "idle" : "cancelled") : "done",
              total: result.frames.length > 0 ? result.frames.length : totalFrames,
              done: result.frames.length,
              message: result.cancelled
                ? background ? tr("自动补图已暂停，可手动生成其余预览图。") : tr("已取消，已生成的缩略图已保留")
                : failures > 0
                  ? tr("已生成 {0}/{1} 帧，{2} 帧失败", result.frames.length - failures, result.frames.length, failures)
                  : result.cacheHitFrames > 0
                    ? tr("已完成（{0} 帧使用缓存）", result.cacheHitFrames)
                    : tr("完成（{0} 帧，{1}）", result.frames.length, formatElapsedMs(result.elapsedMs)),
            });
            return true;
          } catch (error) {
            const raw = toErrorMessage(error);
            const code = bdRipErrorCode(raw);
            thumbRequestRef.current = null;
            if (generation !== thumbGenerationRef.current || thumbCancelRef.current) return false;
            if (background) {
              clearPendingThumbnails();
              setThumbQueue({ state: "idle", total: 0, done: 0, message: null });
              return false;
            }
            // 同盘租约冲突：播放占用已在 waitForPlayerIdle 处理；此处多为抓取/探测/备份占用。
            if (code === "DRIVE_BUSY" && attempt < 2) {
              setThumbQueue((prev) => ({
                ...prev,
                state: "paused",
                message: tr("光驱正被其他任务占用，缩略图生成暂停，2s 后重试…"),
              }));
              await new Promise((resolve) => window.setTimeout(resolve, 2000));
              if (generation !== thumbGenerationRef.current || thumbCancelRef.current) return false;
              if (can("player_status") && !(await waitForPlayerIdle(generation))) return false;
              setThumbQueue((prev) => ({ ...prev, state: "running", message: label }));
              continue;
            }
            setThumbQueue({ state: "error", total: totalFrames, done: 0, message: raw });
            setThumbFrames((prev) => {
              const next = { ...prev };
              for (const item of items) {
                next[item.titleId] = { status: "error", error: raw };
              }
              return next;
            });
            toast.pushError(
              tr("缩略图生成失败"),
              error,
              describeThumbnailError(raw) ?? undefined,
              "task",
            );
            return false;
          }
        }
      } finally {
        thumbBackgroundRef.current = false;
        thumbInFlightRef.current = false;
      }
    },
    [can, finishThumbnails, clearPendingThumbnails, toast, waitForPlayerIdle],
  );

  /** 点击缩略图打开预设和三帧比对。 */
  const openThumbnailModal = useCallback((title: BdTitleDto) => {
    setThumbModal({ titleId: title.id, preset: title.durationSeconds ? "p25" : "ten" });
  }, []);

  const rerunThumbnailModal = (mode: "single" | "three") => {
    if (!thumbModal) return;
    const title = titles?.titles.find((item) => item.id === thumbModal.titleId);
    if (!title) return;
    const base = thumbBase;
    if (!base) return;
    const seconds = thumbnailPresetSeconds(thumbModal.preset, title.durationSeconds);
    const positions = mode === "three" ? suspiciousFrameSeconds(title.durationSeconds)
      : seconds === null ? [] : [seconds];
    if (!positions.length) return;
    void runThumbnailBatch([toThumbnailItem(title, positions)], tr("正在抽取画面…"), base);
  };

  // 组件卸载：取消批次（页面切走时不让抽帧继续占用光驱）。
  useEffect(
    () => () => {
      thumbCancelRef.current = true;
      thumbGenerationRef.current += 1;
      if (thumbRequestRef.current !== null) {
        thumbRequestRef.current = null;
        void discTitleThumbnailCancel().catch(() => {
          // 忽略：批次自身结束也会释放租约。
        });
      }
    },
    [],
  );

  // ─── 抓取设置 ────────────────────────────────────────────────────────
  const [outputDir, setOutputDir] = useState<string>(() => {
    try {
      return window.localStorage.getItem(OUTPUT_DIR_STORAGE_KEY) ?? "";
    } catch {
      return "";
    }
  });
  // 视频输出可复用已有目录，整盘备份只能写入一个新目录。
  const [backupDir, setBackupDir] = useState("");
  // 选择“全部”只对当前这次读出的标题有效，换盘或重新探测后不能沿用。
  const [allFor, setAllFor] = useState<DiscTitlesDto | null>(null);
  const allMode = titles !== null && allFor === titles;
  const [cleanPartial, setCleanPartial] = useState(false);
  // R128：成功抓取后生成 SHA256SUMS.txt（默认开；大文件可关闭以避免额外读盘时间）。
  const [generateSha256Manifest, setGenerateSha256Manifest] = useState(true);
  const [failOnHkStall, setFailOnHkStall] = useState(true);
  // R95：失败标题自动重试设置（默认 1 轮、5s 冷却；只重试 Partial/Failed 中可重试的标题）。
  const [autoRetryFailedTitles, setAutoRetryFailedTitles] = useState(1);
  const [retryCooldownMs, setRetryCooldownMs] = useState(5000);

  // ─── R125：按光驱多抓取任务状态（每盘独立；切盘不丢另一盘）──────────
  const [ripJobs, dispatchRipJobs] = useReducer(bdRipSnapshotReducer, EMPTY_BD_RIP_JOBS);
  const ripJobsRef = useRef(ripJobs);
  ripJobsRef.current = ripJobs;
  /**
   * R133：jobId → 任务开始时间（epoch ms）。
   *
   * 实时事件里没有 `startedAt`：从 `makemkv_rip_start` 返回值与 `makemkv_rip_status`
   * 的 active/last 快照补齐（页面重挂后也能恢复「已用时间」）。
   */
  const ripStartedAtByJobRef = useRef<Map<string, number>>(new Map());
  const capturedLayout = useRef(new Map<string, string>());
  /** 当前作用域的抓取任务视图（后端事件/状态按 jobId+drive 路由后落到对应盘）。 */
  const ripJob = getBdRipJob(ripJobs, scopeKey);
  const jobId = ripJob.jobId;
  const terminalEvent = ripJob.terminal;
  /** R63 Major 8：页面重挂且无实时事件时用 active 快照兜底。 */
  const activeSnapshot = ripJob.active;
  const last = ripJob.last;
  const startBusy = ripJob.startBusy;
  const startError = ripJob.startError;
  const cancelBusy = ripJob.cancelBusy;
  const [hkDismissed, setHkDismissed] = useState(false);
  const [listenErrorDismissed, setListenErrorDismissed] = useState(false);
  /** R56：同盘播放占用冲突（`[DRIVE_BUSY]`）→ 弹窗「先停止播放并继续？」。 */
  const [driveConflict, setDriveConflict] = useState<{
    message: string;
    drive: string;
    mode?: "mkv" | "backup";
  } | null>(null);
  const [stopPlaybackBusy, setStopPlaybackBusy] = useState(false);
  const handledDiscEventSeqRef = useRef(-1);
  const [chapterDiscRevisions, setChapterDiscRevisions] = useState<Record<string, number>>({});
  /** 冲突弹窗焦点管理（打开时聚焦弹窗、关闭时归还焦点）。 */
  const driveConflictDialogRef = useRef<HTMLDivElement | null>(null);
  const driveConflictReturnFocusRef = useRef<HTMLElement | null>(null);

  // 基础焦点管理：打开时聚焦弹窗、关闭时归还焦点。
  useEffect(() => {
    if (driveConflict === null) return;
    driveConflictReturnFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    driveConflictDialogRef.current?.focus();
    return () => {
      driveConflictReturnFocusRef.current?.focus();
      driveConflictReturnFocusRef.current = null;
    };
  }, [driveConflict]);

  // Escape 关闭冲突弹窗（停止播放处理中时忽略，避免中途取消 stop 流程）。
  useEffect(() => {
    if (driveConflict === null) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || stopPlaybackBusy) return;
      event.preventDefault();
      setDriveConflict(null);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [driveConflict, stopPlaybackBusy]);

  /**
   * 读取/接管任务状态（终态事件后 / 页面重挂 / 切盘）。
   *
   * R125：`makemkv_rip_status` 返回**所有**并行任务；这里批量写入 reducer（每盘独立视图），
   * 并只对当前作用域恢复停滞阈值。迟到 active 快照由 reducer 的终态守卫拒绝回滚。
   */
  const applyRipStatus = useCallback((status: BdRipJobStatusDto, requestedAt: number, recover: boolean) => {
    if (recover) dispatchRipJobs({ type: "webUiSnapshot", status, requestedAt });
    else dispatchRipJobs({ type: "sync", ...status, now: requestedAt });
    // R133：从快照补记 startedAt（活动任务 + 最近结束任务；页面重挂/切盘后统计仍可用）。
    for (const job of [...status.active, ...status.last]) {
      const startedAtMs = parseRipStartedAtMs(job.startedAt);
      if (startedAtMs !== null) ripStartedAtByJobRef.current.set(job.jobId, startedAtMs);
    }
    const currentKey = scopeKeyRef.current;
    const active = status.active.find((item) => {
      const key =
        bdRipDriveScopeKey(item.drive) ??
        ripJobsRef.current.jobScope[item.jobId] ??
        BD_RIP_UNKNOWN_SCOPE;
      return key === currentKey;
    });
    if (active !== undefined) {
      // R70 Minor 9：按活动任务真实配置还原「停滞是否自动终止」文案（页面重挂后
      // 本地 failOnHkStall 默认 true 可能与任务实际配置不一致）。
      setFailOnHkStall(active.stallAbortSeconds !== null);
      setListenErrorDismissed(false);
    }
  }, []);

  const syncJobStatus = useCallback(async (expectedJobId: string | null = null) => {
    const revision = taskSnapshotRevisionRef.current;
    const requestedAt = Date.now();
    try {
      const status = await makemkvRipStatus();
      if (!mountedRef.current || revision !== taskSnapshotRevisionRef.current) return;
      applyRipStatus(status, requestedAt, false);
      // 启动回执后可能直接读到终态，尤其是极快任务或事件缺失时。仅同步这一个任务。
      if (expectedJobId && noteBdRipJob) {
        const last = status.last.find((job) => job.jobId === expectedJobId);
        const active = status.active.find((job) => job.jobId === expectedJobId);
        if (last) noteBdRipJob({ type: "syncLast", last, now: requestedAt });
        else if (active) noteBdRipJob({ type: "syncActive", active, now: requestedAt });
      }
    } catch {
      // 状态读取失败不覆盖已有进度；终态事件本身已展示错误。
    }
  }, [applyRipStatus, noteBdRipJob]);

  // A0：只有 `archive_record` 成功后才把 jobId 写入此集合；提交失败不占幂等位。
  const archiveRecordedJobsRef = useRef<Set<string>>(new Set());
  // 同一 jobId 只允许一个在途提交（重复终态事件不再重复 POST/落库）。
  const archiveRecordInFlightJobsRef = useRef<Set<string>>(new Set());
  // 每个 jobId 的累计尝试次数；跨重复终态事件共享上限，避免无限重试。
  const archiveRecordAttemptsRef = useRef<Map<string, number>>(new Map());

  /**
   * 统一提交档案记录：有界重试，成功后才标记 jobId。
   *
   * - 快照尚未就绪 / `archive_record` 失败：按退避间隔重试，最多
   *   {@link ARCHIVE_RECORD_MAX_ATTEMPTS} 次（含首次）；
   * - 成功（含后端同 jobId 幂等命中）才写入去重集合，并通知档案页刷新；
   * - 最终失败如实 toast「未保存」；不把 jobId 当作已记录，但累计上限阻止后续无限重试。
   */
  const submitArchiveRecord = useCallback(
    async (
      jobId: string,
      buildRecord: () => Promise<ArchiveRecordInput>,
    ): Promise<void> => {
      if (!canRecordArchive) return;
      if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
      if (
        archiveRecordedJobsRef.current.has(jobId) ||
        archiveRecordInFlightJobsRef.current.has(jobId)
      ) {
        return;
      }
      const attemptsUsed = archiveRecordAttemptsRef.current.get(jobId) ?? 0;
      if (attemptsUsed >= ARCHIVE_RECORD_MAX_ATTEMPTS) return;
      archiveRecordInFlightJobsRef.current.add(jobId);
      let lastError: unknown = null;
      try {
        for (let attempt = attemptsUsed; attempt < ARCHIVE_RECORD_MAX_ATTEMPTS; attempt += 1) {
          archiveRecordAttemptsRef.current.set(jobId, attempt + 1);
          try {
            const record = await buildRecord();
            if (isStagedCapture(record.outputDir)) return;
            await archiveRecord(record);
            // 后端以 jobId 幂等；成功返回（含 duplicate=true）后前端不再重试。
            archiveRecordedJobsRef.current.add(jobId);
            notifyArchiveChanged();
            return;
          } catch (error) {
            lastError = error;
            const retryDelay = ARCHIVE_RECORD_RETRY_DELAYS_MS[attempt];
            if (retryDelay !== undefined && attempt + 1 < ARCHIVE_RECORD_MAX_ATTEMPTS) {
              await new Promise<void>((resolve) => {
                window.setTimeout(resolve, retryDelay);
              });
              if (!mountedRef.current) return;
            }
          }
        }
        toast.pushError(tr("档案未记录"), lastError, tr(ARCHIVE_RECORD_FAILURE_HINT), "task");
        return;
      } finally {
        archiveRecordInFlightJobsRef.current.delete(jobId);
      }
    },
    [canRecordArchive, toast],
  );

  /**
   * A0 档案盒：BD/DVD MKV 抓取终态（成功/部分/失败/取消）自动落库。
   *
   * - 只读 `makemkv_rip_status` 快照（不改变抓取行为/结果展示）；
   * - 档案写失败只 toast 警告，**不阻断**抓取结果；
   * - 同 jobId 幂等、同 discId 归并 capture 由后端保证。
   */
  const recordBdRipToArchive = useCallback(
    async (jobId: string, driveHint: string | null) => {
      await submitArchiveRecord(jobId, async () => {
        const snapshot = await makemkvRipStatus();
        const last = snapshot.last.find((job) => job.jobId === jobId);
        // 终态事件后若快照尚未带 result（极端时序），当作可重试失败；不能用空记录
        // 占用 jobId 幂等位，也不能提示「已保存」。
        if (last === undefined || last.result === null) {
          throw new Error(tr("抓取结果尚未同步完成"));
        }
        const result = last.result;
        const drive = last.drive ?? driveHint;
        const probeScope = archiveProbeScopeKey({ drive, source: last.source });
        const titles = getDiscProbeScope(probeStatesRef.current, probeScope).titles;
        const discId = titles?.disc.discId ?? null;
        const outputs = result.outputs.map((output) => ({
          kind: "mkv",
          path: output.path,
          fileName: output.fileName,
          sizeBytes: output.sizeBytes,
          sha256: null,
        }));
        const outputBytes = outputs.reduce((total, output) => total + (output.sizeBytes ?? 0), 0);
        const record: ArchiveRecordInput = {
          jobId,
          kind: archiveKindFromProbe(titles),
          mode: "mkv",
          status: result.status,
          title: archiveTitleFromProbe(titles, result.outputDir),
          volumeLabel: titles?.disc.name ?? null,
          discId,
          discIdSource: discId !== null ? "makemkvCinfo32" : "unavailable",
          matchKey: discId !== null ? `disc:${discId}` : null,
          isUhd: titles !== null ? looksLikeUhd(titles.titles) : null,
          titleCount: titles?.disc.titlesCount ?? titles?.titles.length ?? null,
          sizeBytes: outputBytes > 0 ? outputBytes : null,
          drive,
          driveModel: null,
          startedAt: last.startedAt,
          finishedAt: last.finishedAt,
          elapsedMs: result.elapsedMs,
          sourceKind: archiveSourceKindFromRobotSource(last.source),
          sourcePath: archiveSourcePathFromRobotSource(last.source),
          outputDir: result.outputDir,
          titles: archiveTitlesSnapshot(titles),
          tracks: [],
          cuePath: null,
          outputs,
          manifestPath: result.manifestPath,
          manifestFiles: result.manifestFiles,
          manifestSkippedReason: result.manifestSkippedReason,
          manifestError: result.manifestError,
          warnings: result.warnings,
          error: last.error !== null ? `[${last.error.code}] ${last.error.message}` : null,
          titlesCompleted: result.titlesCompleted,
          titlesTotal: result.titlesTotal,
          verification: null,
          coverPath: null,
        };
        return record;
      });
    },
    [submitArchiveRecord],
  );

  const onProgress = useCallback(
    (event: BdRipEventDto) => {
      if (!mountedRef.current) return;
      // R125：所有盘的合法事件都写入对应盘槽位（不再用单一 jobId 过滤掉其它盘进度）。
      dispatchRipJobs({ type: "event", event, now: Date.now() });
      if (event.hkStalled || event.stalled) setHkDismissed(false);
      if (isBdTerminalPhase(event.phase)) {
        // 读一次状态把该 job 的终态结果（last）落到对应盘；不影响其它盘并行任务。
        void syncJobStatus(event.jobId);
        // A0：抓取终态自动落库（失败只 toast，不影响抓取结果）。
        void recordBdRipToArchive(event.jobId, event.drive);
      }
    },
    [recordBdRipToArchive, syncJobStatus],
  );

  // R125：事件按 jobId+drive 在 reducer 内路由；hook 不按单一 jobId 过滤（expectedJobId=null）。
  const { listenError } = useBdRipProgress(onProgress, null);

  // ─── 光驱枚举 / 探测 ─────────────────────────────────────────────────
  const refreshDrives = useCallback(async () => {
    setDrivesError(null);
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setDrives([]);
      return;
    }
    try {
      const list = await discListDrives();
      if (!mountedRef.current) return;
      setDrives(list);
      // 无选择/所选盘已消失 → 回退首个可用光驱（只写全局 store，不探测/UAC/挂载）。
      const current = getSelectedDrive();
      if (current === null || !list.some((item) => item.drive === current)) {
        setSelectedDrive(list.length > 0 ? list[0].drive : null);
      }
    } catch (error) {
      if (mountedRef.current) setDrivesError(toErrorMessage(error));
    }
  }, []);

  // ─── BDMV 原盘整盘备份内联状态（共用上方光驱与输出目录，严格遵守物理盘与按盘租约边界） ───
  const [backupStatus, setBackupStatus] = useState<MakemkvBackupJobStatusDto | null>(null);
  const [backupJobId, setBackupJobId] = useState<string | null>(null);
  const backupJobIdRef = useRef<string | null>(null);
  const [backupStarted, setBackupStarted] = useState<MakemkvBackupStartedDto | null>(null);
  const [backupLastFinished, setBackupLastFinished] = useState<MakemkvBackupLastJobDto | null>(
    null,
  );
  const [backupTerminalEvent, setBackupTerminalEvent] = useState<MakemkvBackupEventDto | null>(
    null,
  );
  const [backupStartBusy, setBackupStartBusy] = useState(false);
  const [backupCancelBusy, setBackupCancelBusy] = useState(false);
  const [backupStartError, setBackupStartError] = useState<string | null>(null);
  const [backupEjectNotice, setBackupEjectNotice] = useState<string | null>(null);

  const applyBackupStatus = useCallback((snapshot: MakemkvBackupJobStatusDto, expectedJobId: string | null) => {
    setBackupStatus(snapshot);
    if (snapshot.active !== null) {
      backupJobIdRef.current = snapshot.active.jobId;
      setBackupJobId(snapshot.active.jobId);
      setBackupTerminalEvent(null);
      return;
    }
    const lastSnap = snapshot.last;
    if (lastSnap !== null && (expectedJobId === null || lastSnap.jobId === expectedJobId)) {
      setBackupLastFinished(lastSnap);
    }
    if (expectedJobId === null || lastSnap === null || lastSnap.jobId === expectedJobId) {
      backupJobIdRef.current = null;
      setBackupJobId(null);
      setBackupTerminalEvent(null);
    }
  }, []);

  const syncBackupStatus = useCallback(async (expectedJobId: string | null = null) => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    const revision = taskSnapshotRevisionRef.current;
    try {
      const snapshot = await makemkvBackupStatus();
      if (!mountedRef.current || revision !== taskSnapshotRevisionRef.current) return;
      applyBackupStatus(snapshot, expectedJobId);
    } catch {
      // 忽略只读轮询失败
    }
  }, [applyBackupStatus]);

  /**
   * A0 档案盒：BDMV 原盘备份终态自动落库（成功/失败/取消都记录）。
   *
   * 备份结果 DTO 没有字节总量（MakeMKV backup 不报告），这里 `sizeBytes` 传 null，
   * 由后端 `archive_record` 对 `createdEntries[].path` 做只读 stat 补全（文件取长度、
   * 目录递归汇总并汇总到 `stats.totalBytes`）；前端不猜测、不伪造大小。
   */
  const recordBackupToArchive = useCallback(
    async (jobId: string) => {
      await submitArchiveRecord(jobId, async () => {
        const snapshot = await makemkvBackupStatus();
        const last = snapshot.last;
        if (last === null || last.jobId !== jobId || last.result === null) {
          throw new Error(tr("备份结果尚未同步完成"));
        }
        const result = last.result;
        const probeScope = archiveProbeScopeKey({ drive: last.drive, source: last.source });
        const titles = getDiscProbeScope(probeStatesRef.current, probeScope).titles;
        const discId = titles?.disc.discId ?? null;
        const status: ArchiveCaptureStatus =
          result.status === "success" ||
          result.status === "partial" ||
          result.status === "failed" ||
          result.status === "cancelled"
            ? result.status
            : last.ok
              ? "success"
              : "failed";
        const outputs = result.createdEntries.map((entry) => {
          const parts = entry.path.split(/[\\/]/).filter((part) => part.length > 0);
          return {
            kind: "backupEntry",
            path: entry.path,
            fileName: parts.length > 0 ? parts[parts.length - 1] : entry.path,
            sizeBytes: null,
            sha256: null,
          };
        });
        const record: ArchiveRecordInput = {
          jobId,
          kind: archiveKindFromProbe(titles),
          mode: "bdmvBackup",
          status,
          title: archiveTitleFromProbe(titles, result.destination),
          volumeLabel: titles?.disc.name ?? null,
          discId,
          discIdSource: discId !== null ? "makemkvCinfo32" : "unavailable",
          matchKey: discId !== null ? `disc:${discId}` : null,
          isUhd: titles !== null ? looksLikeUhd(titles.titles) : null,
          titleCount: titles?.disc.titlesCount ?? titles?.titles.length ?? null,
          sizeBytes: null,
          drive: last.drive,
          driveModel: null,
          startedAt: last.startedAt,
          finishedAt: last.finishedAt,
          elapsedMs: result.elapsedMs,
          sourceKind: archiveSourceKindFromRobotSource(last.source),
          sourcePath: archiveSourcePathFromRobotSource(last.source),
          outputDir: result.destination,
          titles: archiveTitlesSnapshot(titles),
          tracks: [],
          cuePath: null,
          outputs,
          manifestPath: null,
          manifestFiles: null,
          manifestSkippedReason: null,
          manifestError: null,
          warnings: result.warnings,
          error: last.error !== null ? `[${last.error.code}] ${last.error.message}` : null,
          titlesCompleted: null,
          titlesTotal: null,
          verification: null,
          coverPath: null,
        };
        return record;
      });
    },
    [submitArchiveRecord],
  );

  const onBackupEvent = useCallback(
    (event: MakemkvBackupEventDto) => {
      if (!mountedRef.current) return;
      if (backupJobIdRef.current === null) {
        backupJobIdRef.current = event.jobId;
        setBackupJobId(event.jobId);
        setBackupEjectNotice(null);
      }
      if (isMakemkvBackupTerminalPhase(event.phase)) {
        setBackupTerminalEvent(event);
        void syncBackupStatus(event.jobId);
        // A0：备份终态自动落库（失败只 toast 警告，不影响备份结果）。
        void recordBackupToArchive(event.jobId);
      }
    },
    [recordBackupToArchive, syncBackupStatus],
  );

  const { event: backupLiveEvent, reset: resetBackupEvent } = useMakemkvBackupProgress(
    onBackupEvent,
    backupJobId,
  );

  useEffect(() => subscribeWebUiTaskSnapshot(({ status, requestedAt }) => {
    taskSnapshotRevisionRef.current += 1;
    applyProbeStatus(status.discProbe, requestedAt, true);
    applyRipStatus(status.makemkvRip, requestedAt, true);
    resetBackupEvent();
    setBackupStarted((started) => started?.jobId === status.backup.active?.jobId ? started : null);
    applyBackupStatus(status.backup, null);
  }), [applyBackupStatus, applyProbeStatus, applyRipStatus, resetBackupEvent]);

  useEffect(() => {
    // 由光驱首页托管时复用其合并后的驱动器列表，避免另一份枚举重置用户的选择。
    if (!hasSharedDrives) void refreshDrives();
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    void syncJobStatus(null);
    void syncProbeStatus();
    void syncBackupStatus(null);
  }, [hasSharedDrives, refreshDrives, syncBackupStatus, syncJobStatus, syncProbeStatus]);

  /** 切盘/换来源：取消缩略图队列并清空帧（缩略图只属于当前盘，不能混用另一盘标题）。 */
  const resetThumbnailSession = useCallback(() => {
    resetThumbnails(tr("来源或光驱已切换，缩略图生成已取消"));
    setHkDismissed(false);
    setBackupStartError(null);
    dispatchRipJobs({ type: "clearError", key: scopeKeyRef.current });
  }, [resetThumbnails]);

  /**
   * D12：当前光驱变化（本页选择 / 光盘页槽位 / 硬件页 / 高级页都写同一 store）时做切盘清理：
   * 停止标题预览并清空缩略图会话（缩略图只属于当前盘，不能混用到另一盘）。镜像/目录
   * 来源（discMode=false）下不因物理盘符变化误停本地预览。
   */
  const lastDriveRef = useRef<string>(drive);
  useEffect(() => {
    if (lastDriveRef.current === drive) return;
    lastDriveRef.current = drive;
    if (!discMode) return;
    stopPreviewForSwitch(tr("已切换光驱"));
    resetThumbnailSession();
  }, [discMode, drive, resetThumbnailSession, stopPreviewForSwitch]);

  // 切换光驱（仅 disc 来源）：只写全局 store 并切换展示作用域——**不取消**另一盘正在跑的
  // 探测或抓取（按盘状态由 reducer 隔离）！
  const selectDrive = useCallback(
    (letter: string) => {
      if (letter === drive && sourceKind === "disc") return;
      stopPreviewForSwitch(tr("已切换光驱"));
      resetThumbnailSession();
      setDiscMode(true);
      setSelectedDrive(letter);
    },
    [drive, resetThumbnailSession, sourceKind, stopPreviewForSwitch],
  );

  /** R81：切换媒体来源种类（disc / iso / file / dev）；非物理光盘自动回退为 MKV 提取模式。 */
  const selectSourceKind = useCallback(
    (kind: BdSourceKind) => {
      if (kind === sourceKind) return;
      stopPreviewForSwitch(tr("已切换媒体来源"));
      resetThumbnailSession();
      if (kind === "disc") {
        // 物理光盘：只切展示，**不写入**共享来源（避免清空/覆盖另一侧本地路径）。
        setDiscMode(true);
        return;
      }
      setDiscMode(false);
      // 种类切换时与共享 store 同步 kind：路径类来源（iso/bdmv/file）互相沿用同一路径，
      // 避免切个类型就把另一侧（LOCAL 播放输入）已填的路径清掉；dev 与路径语义不同、
      // 不沿用（沿用也仍会走原 `validateSourceValue` 与后端校验，不改变命令语义）。
      const keepValue = canReuseLocalValue(kind, sharedLocalSource.kind);
      writeSharedSourceValue(kind, keepValue ? sharedLocalSource.value : "");
      setExportMode("mkv");
    },
    [
      resetThumbnailSession,
      sharedLocalSource.kind,
      sharedLocalSource.value,
      sourceKind,
      stopPreviewForSwitch,
      writeSharedSourceValue,
    ],
  );

  // 与顶层「光盘」中枢（OpticalHub）同步槽位种类；盘符本身来自同一全局 store，
  // 切盘清理由上方 drive 变化 effect 统一处理（本效果不再写第二份盘符）。
  useEffect(() => {
    if (externalSource === undefined) return;
    if (externalSource.mode === "disc") {
      if (!discMode) {
        stopPreviewForSwitch(tr("已切换光驱"));
        resetThumbnailSession();
        setDiscMode(true);
      }
    } else if (discMode) {
      // 切到 LOCAL 槽位：只切换为共享本地来源展示，**不清空**共享来源——
      // 值来自 store，另一侧输入过的路径原样保留；store 为空时才回落到 iso 空输入。
      stopPreviewForSwitch(tr("已切换为镜像/目录来源"));
      resetThumbnailSession();
      setDiscMode(false);
      setExportMode("mkv");
    }
  }, [discMode, externalSource, resetThumbnailSession, stopPreviewForSwitch]);

  // 另一侧（光盘页 LOCAL 播放输入）修改共享来源时同步到抓取侧：值本身由 store 驱动，
  // 这里只做切源清理（停预览/清缩略图），**不自动探测/抓取**。本侧写入已记录在
  // sharedSourceSeenRef，不会重复触发；disc/非法/缺失值不猜，保持当前抓取侧状态。
  useEffect(() => {
    const seen = sharedSourceSeenRef.current;
    if (
      seen.kind === sharedLocalSource.kind &&
      seen.value === sharedLocalSource.value
    ) {
      return;
    }
    sharedSourceSeenRef.current = sharedLocalSource;
    if (discMode || sharedRipKind === null) return;
    const kindChanged = seen.kind !== sharedLocalSource.kind;
    stopPreviewForSwitch(kindChanged ? tr("已同步共享媒体来源") : tr("已修改媒体来源"));
    if (kindChanged) resetThumbnailSession();
  }, [
    discMode,
    resetThumbnailSession,
    sharedLocalSource,
    sharedRipKind,
    stopPreviewForSwitch,
  ]);

  /** 当前来源是否可用于探测/抓取（disc = 已选光驱；其它 = 已填写来源值）。 */
  const sourceReady = sourceKind === "disc" ? drive !== "" : sourceValue.trim() !== "";

  const probeTitles = useCallback(
    async (forceRefresh: boolean) => {
      if (!sourceReady) return;
      // 本次请求绑定的作用域：异步期间用户切盘/改来源也不会把结果写到别的盘。
      const requestKey = scopeKey;
      // 防双击/竞态：该作用域已在探测时不重复发起（后端同盘第二 probe 也会 busy，
      // 但重复 invoke 的失败会把已在跑探测的进度状态覆盖成 error）。
      if (getDiscProbeScope(probeStatesRef.current, requestKey).status === "probing") {
        return;
      }
      // R81：非光盘来源先做客户端格式校验（绝对路径/设备名格式），避免明显非法请求。
      if (sourceKind !== "disc") {
        const checked = validateSourceValue(sourceKind, sourceValue);
        if (!checked.ok) {
          dispatchProbe({
            type: "failure",
            key: requestKey,
            error: `[MAKEMKV_INVALID_SOURCE] ${checked.message}`,
          });
          return;
        }
      }
      const thumbRead = Symbol();
      if (thumbDriveKey) thumbDiscReads.current.set(thumbDriveKey, thumbRead);
      // ── R117 preflight（前端侧）：点「读取视频列表」后先清空**该光驱**上一轮 session ──
      // 只清本作用域 session（标题/错误/进度/缩略图/预览绑定）；**不清**其它光驱状态，
      // 也不清后端标题缓存/校准缓存/KEYDB/用户设置。后端还会做同盘残留进程/租约 preflight。
      const previewSession = previewRef.current;
      if (previewSession !== null) {
        await stopPreview({
          notice: tr("已停止预览，开始读取视频列表。"),
        });
      }
      setHkDismissed(false);
      pendingScopeRef.current = requestKey;
      dispatchProbe({ type: "start", key: requestKey, now: Date.now() });
      // R110：重新探测 = 该盘标题列表可能变化 → 取消旧缩略图队列并清空（只影响当前缩略图会话）。
      if (scopeKeyRef.current === requestKey) {
        resetThumbnails(tr("正在重新读取视频列表，缩略图队列已清空"));
      }
      try {
        // R81：disc 用旧 drive 字段（保持盘符/租约语义）；iso/file/dev 用 sourceKind+path。
        // R117/R118：静默检测/自动重试/salvage 用后端产品默认（25s/20s、重试 1 次、
        // 输出完整后 2.5s salvage）；需要调参时传 stallDetectSeconds/startupStallSeconds/
        // autoRetryStalls/probeTotalBudgetMs/salvageAfterMs 覆盖（后端会再钳制）。
        const request: DiscListTitlesRequest =
          sourceKind === "disc"
            ? { drive, forceRefresh, hkStallSeconds: 35, hkAbortSeconds: 120 }
            : {
                sourceKind,
                path: sourceValue.trim(),
                forceRefresh,
                hkStallSeconds: 35,
                hkAbortSeconds: 120,
              };
        const dto = await discListTitles(request);
        if (!mountedRef.current) return;
        // R78/R81：探测结果必须绑定本次请求的来源——多盘/多来源时不得静默串标题。
        if (sourceKind === "disc") {
          if (dto.drive !== null && dto.drive !== drive) {
            dispatchProbe({
              type: "failure",
              key: requestKey,
              error: tr("[MAKEMKV_DRIVE_MISMATCH] 标题列表属于光驱 {0}，与当前光驱 {1} 不一致，已忽略本次结果，请重新读取。", formatDriveBadge(dto.drive), formatDriveBadge(drive)),
            });
            return;
          }
        } else {
          const expected = expectedRobotSource(sourceKind, sourceValue);
          if (expected !== null && !robotSourceMatches(expected, dto.source)) {
            dispatchProbe({
              type: "failure",
              key: requestKey,
              error: tr("[MAKEMKV_SOURCE_MISMATCH] 标题列表来源 {0} 与当前来源 {1} 不一致，已忽略本次结果，请重新读取。", dto.source, expected),
            });
            return;
          }
        }
        if (thumbDriveKey && thumbDiscReads.current.get(thumbDriveKey) === thumbRead) {
          thumbDiscReads.current.set(thumbDriveKey, dto);
        }
        dispatchProbe({
          type: "success",
          key: requestKey,
          titles: dto,
          selected: new Set(defaultSelectedTitleIds(dto.titles, dto.similarLongTitles, dto.guide)),
          now: Date.now(),
        });
      } catch (error) {
        if (!mountedRef.current) return;
        const raw = toErrorMessage(error);
        if (raw.startsWith("[MAKEMKV_CANCELLED]")) {
          // 取消是用户主动操作：不当作错误红框，给出恢复提示（标题表保留，不会被清空）。
          dispatchProbe({
            type: "cancelled",
            key: requestKey,
            notice:
              tr("读取已取消，可重新点击「读取视频列表」。"),
          });
        } else {
          dispatchProbe({ type: "failure", key: requestKey, error: raw });
        }
      }
    },
    [
      drive,
      sourceKind,
      sourceReady,
      sourceValue,
      scopeKey,
      thumbDriveKey,
      resetThumbnails,
      stopPreview,
    ],
  );

  /**
   * 取消正在进行的标题探测（R61：后端置取消令牌 + 终止 Job Object，立即返回）。
   *
   * R124：默认取消**当前光驱**的探测（按该作用域的 `probeId` 精确取消，不影响其它盘）；
   * 若事件尚未到达则先查 `disc_probe_status` 按盘符匹配。`scopeKeyToCancel` 供「另一盘
   * 探测中」卡片直接取消其它光驱。
   */
  const cancelProbe = useCallback(
    async (scopeKeyToCancel: DiscProbeScopeKey = scopeKey) => {
      setProbeCancelBusy(true);
      try {
        let probeId = getDiscProbeScope(probeStatesRef.current, scopeKeyToCancel).probeId;
        if (probeId === null) {
          const status = await discProbeStatus();
          probeId =
            status.probes.find(
              (probe) => driveScopeKey(probe.drive) === scopeKeyToCancel,
            )?.probeId ?? null;
        }
        if (probeId === null) {
          toast.push({
            source: "user",
            kind: "warn",
            title: tr("没有正在进行的读取任务"),
            message: tr("当前没有正在进行的读取任务。"),
          });
          return;
        }
        await discProbeCancel(probeId);
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("已请求取消读取"),
          message: tr("正在终止 MakeMKV 进程…"),
        });
      } catch (error) {
        toast.pushError(tr("取消读取失败"), error, undefined, "user");
      } finally {
        if (mountedRef.current) setProbeCancelBusy(false);
      }
    },
    [scopeKey, toast],
  );

  // R124：其它光驱正在探测（切盘时显示「另一盘探测中」并可切回查看/取消）。
  const otherProbes = useMemo(
    () => probingScopes(probeStates, scopeKey),
    [probeStates, scopeKey],
  );

  // 「探测中… 已 N 秒」计时（后端事件只给阶段/HK 变化；秒数本地计时，避免事件频率影响 UX）。
  const [probeClock, setProbeClock] = useState(() => Date.now());
  useEffect(() => {
    // 当前盘或其它盘仍在探测时都保持本地计时（其它盘卡片也要显示「已 N 秒」）。
    if (!titlesBusy && otherProbes.length === 0) return;
    setProbeClock(Date.now());
    const timer = window.setInterval(() => setProbeClock(Date.now()), 500);
    return () => window.clearInterval(timer);
  }, [titlesBusy, probeStartedAt, otherProbes.length]);
  const probeElapsedSec =
    titlesBusy && probeStartedAt !== null
      ? Math.max(0, Math.floor((probeClock - probeStartedAt) / 1000))
      : 0;

  // ─── 开始 / 取消 ─────────────────────────────────────────────────────
  const persistOutputDir = (value: string) => {
    try {
      window.localStorage.setItem(OUTPUT_DIR_STORAGE_KEY, value);
    } catch {
      // localStorage 不可用（隐私模式）不影响抓取。
    }
  };

  /**
   * 原生选择器（目录）：取消 → `null`（不提示、不报错）；失败 → toast 可复制原文。
   *
   * 只返回路径，不写 state、不触发任何抓取/备份/安装动作。
   */
  const browseDirectory = useCallback(
    async (title: string, current: string): Promise<string | null> => {
      try {
        return await dialogPickFolder({
          title,
          // 仅把已有绝对路径作为预选目录；不存在时由系统对话框自行回退。
          defaultPath: isAbsoluteMediaPath(current.trim()) ? current.trim() : null,
        });
      } catch (error) {
        toast.pushError(
          tr("打开文件夹选择器失败"),
          error,
          tr("系统选择器不可用，可直接输入完整路径。"),
          "user",
        );
        return null;
      }
    },
    [toast],
  );

  /** 原生选择器（文件）：取消 → `null`（不提示、不报错）；失败 → toast 可复制原文。 */
  const browseFile = useCallback(
    async (
      title: string,
      current: string,
      filters: DialogFilter[],
    ): Promise<string | null> => {
      try {
        return await dialogPickFile({
          title,
          defaultPath: isAbsoluteMediaPath(current.trim()) ? current.trim() : null,
          filters,
        });
      } catch (error) {
        toast.pushError(
          tr("打开文件选择器失败"),
          error,
          tr("系统选择器不可用，可直接输入完整路径。"),
          "user",
        );
        return null;
      }
    },
    [toast],
  );

  /** 只回填路径，不启动任务。备份路径不会覆盖上次保存视频的目录。 */
  const browseOutputDir = useCallback(async () => {
    const picked = await browseDirectory(
      exportMode === "mkv" ? tr("选择保存视频的文件夹") : tr("选择备份位置，将自动创建新文件夹"),
      outputDir,
    );
    if (picked === null) return;
    if (exportMode === "backup") {
      setBackupDir(newOutputPath(picked, "Disc"));
    } else {
      setOutputDir(picked);
      persistOutputDir(picked);
    }
  }, [browseDirectory, exportMode, outputDir]);

  /** 来源值「浏览…」：ISO 选文件、BDMV 选目录；只写回输入框，**不自动探测/抓取**。 */
  const browseSourceValue = useCallback(async () => {
    const picked =
      sourceKind === "file"
        ? await browseDirectory(tr("选择 BDMV / VIDEO_TS 目录"), sourceValue)
        : await browseFile(tr("选择 ISO 镜像文件"), sourceValue, ISO_FILE_FILTERS);
    if (picked === null) return;
    // 与手输 onChange 一致：先停止预览（避免切换来源时 mpv 仍占用旧 ISO/目录）。
    stopPreviewForSwitch(tr("已修改媒体来源"));
    writeSharedSourceValue(sourceKind, picked);
  }, [
    browseDirectory,
    browseFile,
    sourceKind,
    sourceValue,
    stopPreviewForSwitch,
    writeSharedSourceValue,
  ]);

  /** 媒体类型（BD 蓝光按 2160p/4K 启发式细分 UHD；只影响 1x 常量选择）。 */
  const ripMediaKind: RipMediaKind = useMemo(
    () =>
      resolveRipMediaKind(
        titles?.disc.mediaKind ?? null,
        titles !== null && looksLikeUhd(titles.titles),
      ),
    [titles],
  );
  // 与实际请求共用标题顺序。只在启动成功时登记一次，切盘或切页不改写其它任务的依据。
  const ripSizes = useMemo(
    () => ripTitleSizes(titles?.titles ?? [], allMode ? null : selected),
    [allMode, selected, titles],
  );

  const startRip = useCallback(async () => {
    if (!sourceReady) return;
    // R110：开始抓取前取消缩略图队列（避免抽帧与抓取争用同一光驱/来源）。
    cancelThumbnailQueue(tr("已开始抓取，缩略图生成已停止"));
    // R78/R81：标题列表必须与当前来源一致（多盘/多来源时不得用 A 源标题抓 B 源）。
    const expectedSource =
      sourceKind === "disc" ? null : expectedRobotSource(sourceKind, sourceValue);
    const sourceBound =
      titles !== null &&
      (sourceKind === "disc"
        ? titles.drive === drive
        : expectedSource === null || robotSourceMatches(expectedSource, titles.source));
    const requestKey = scopeKey;
    const requestDrive =
      sourceKind === "disc" ? drive : sourceKind === "dev" ? devDeviceLetter(sourceValue) : null;
    if (!sourceBound) {
      dispatchRipJobs({
        type: "startFailed",
        key: requestKey,
        error:
          sourceKind === "disc"
            ? tr("[MAKEMKV_DRIVE_MISMATCH] 请先为所选光驱读取视频列表，再开始抓取。")
            : tr("[MAKEMKV_SOURCE_MISMATCH] 请先为当前来源读取视频列表，再开始抓取。"),
        now: Date.now(),
      });
      return;
    }
    const titleIds = allMode ? [] : [...selected].sort((left, right) => left - right);
    if (!allMode && titleIds.length === 0) {
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("未选择标题"),
        message: tr("请至少选择一个视频。"),
      });
      return;
    }
    if (!isAbsoluteMediaPath(outputDir)) {
      dispatchRipJobs({
        type: "startFailed",
        key: requestKey,
        error:
          tr("[MAKEMKV_INVALID_OUTPUT_DIR] 输出目录需为完整路径（如 D:\\Rips），不存在时会自动创建。"),
        now: Date.now(),
      });
      return;
    }
    // R125：启动中只影响**当前盘**（另一盘在跑/启动中不阻塞本盘）。
    dispatchRipJobs({
      type: "startRequest",
      key: requestKey,
      drive: requestDrive,
      now: Date.now(),
    });
    try {
      // R109：非光驱租约预览（ISO/BDMV 目录）与抓取不占用同一设备租约，但开始抓取前先结束
      // 预览，避免同一 ISO/目录被 mpv 与 MakeMKV 两个进程同时读；物理光盘预览仍由后端
      // `[DRIVE_BUSY]` 走「先停止播放并继续」确认流程（不绕过设备租约）。
      const previewSession = previewRef.current;
      if (previewSession !== null && previewSession.occupiedDrive === null) {
        await stopPreview({
          notice: tr("已停止预览，开始抓取。"),
        });
      }
      // R81：disc 保持旧 drive 字段；iso/file/dev 使用 sourceKind+path（后端统一解析/租约）。
      const started = await makemkvRipStart({
        ...(sourceKind === "disc"
          ? { drive }
          : { sourceKind, path: sourceValue.trim() }),
        ...(titles?.guide ? { expectedLayoutKey: titles.guide.layoutKey } : {}),
        titleIds: allMode ? null : titleIds,
        all: allMode,
        outputDir: outputDir.trim(),
        cleanPartial,
        // R95：失败标题自动重试（0..2 轮 + 冷却毫秒；后端会再钳制）。
        autoRetryFailedTitles,
        retryCooldownMs,
        // R128：成功后生成 SHA256 清单（默认开；失败/部分完成不会生成成功清单）。
        generateSha256Manifest,
        hkStallSeconds: 35,
        hkAbortSeconds: failOnHkStall ? 120 : 0,
        allTitleCount: allMode && titles !== null ? titles.titles.length : null,
      });
      if (!mountedRef.current) return;
      if (titles?.guide) {
        capturedLayout.current.set(started.jobId, titles.guide.layoutKey);
        if (capturedLayout.current.size > 128) {
          const oldest = capturedLayout.current.keys().next().value;
          if (oldest) capturedLayout.current.delete(oldest);
        }
      }
      const startedAtMs = parseRipStartedAtMs(started.startedAt);
      const receipt = {
        type: "started" as const,
        key: requestKey,
        drive: requestDrive,
        jobId: started.jobId,
        now: Date.now(),
        rate: { mediaKind: ripMediaKind, ...ripSizes, startedAtMs },
      };
      dispatchRipJobs(receipt);
      noteBdRipJob?.(receipt);
      if (startedAtMs !== null) ripStartedAtByJobRef.current.set(started.jobId, startedAtMs);
      persistOutputDir(outputDir.trim());
      toast.push({
        source: "task",
        kind: "success",
        title: tr("抓取已启动"),
        message: tr("{0} → {1}（{2} 个标题）", started.source, started.outputDir, started.titleCount),
        detail: tr("左下角可以查看速度和剩余时间，或停止这次抓取。"),
      });
      // 极快任务兜底：立即同步一次状态（终态可能先于事件到达 UI）。
      void syncJobStatus(started.jobId);
    } catch (error) {
      if (!mountedRef.current) return;
      const raw = toErrorMessage(error);
      dispatchRipJobs({ type: "startFailed", key: requestKey, error: raw, now: Date.now() });
      // 仅物理盘/dev 可解析盘符可能触发 [DRIVE_BUSY]（ISO/目录不占租约）。
      const conflictLetter =
        sourceKind === "disc" ? drive : sourceKind === "dev" ? devDeviceLetter(sourceValue) : null;
      if (raw.startsWith("[DRIVE_BUSY]") && conflictLetter !== null) {
        setDriveConflict({ message: raw, drive: conflictLetter });
      } else {
        toast.pushError(tr("抓取启动失败"), error, describeBdRipError(raw) ?? undefined, "user");
      }
    }
  }, [
    sourceReady,
    sourceKind,
    sourceValue,
    drive,
    allMode,
    selected,
    outputDir,
    cleanPartial,
    generateSha256Manifest,
    failOnHkStall,
    autoRetryFailedTitles,
    retryCooldownMs,
    titles,
    scopeKey,
    noteBdRipJob,
    ripMediaKind,
    ripSizes,
    stopPreview,
    syncJobStatus,
    toast,
    cancelThumbnailQueue,
  ]);

  const cancelRip = useCallback(async () => {
    const current = ripJobsRef.current.byScope[scopeKeyRef.current];
    if (current === undefined || current.jobId === null) return;
    dispatchRipJobs({ type: "cancelBusy", key: current.key, busy: true });
    try {
      await makemkvRipCancel(current.jobId, current.drive);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消抓取"),
        message: tr("正在终止 MakeMKV 进程…"),
      });
    } catch (error) {
      toast.pushError(tr("取消抓取失败"), error, undefined, "user");
    } finally {
      if (mountedRef.current) {
        dispatchRipJobs({ type: "cancelBusy", key: current.key, busy: false });
      }
    }
  }, [toast]);

  // ─── 一键全屏播放菜单 & 一键部署 LibMMBD & 原盘备份启动/取消 ─────────────
  const deployLibmmbdInline = useCallback(async () => {
    setLibmmbdDeployBusy(true);
    try {
      const res = await depsDeployLibmmbd();
      toast.push({ source: "task", kind: "success", title: tr("LibMMBD 部署完成"), message: res.message });
      onRefreshProbe();
    } catch (error) {
      toast.pushError(tr("部署 LibMMBD 失败"), error, undefined, "task");
    } finally {
      if (mountedRef.current) setLibmmbdDeployBusy(false);
    }
  }, [onRefreshProbe, toast]);

  const startMenuPlayback = useCallback(async (options?: { forceRestart?: boolean }) => {
    if (!sourceReady || menuPlayBusy) return;
    // 保护用户已打开的 mpv 章节菜单：默认不停止/重启正在运行的播放会话，
    // 只有章节卡片的「重启菜单」显式传 forceRestart 才允许重启。
    if (playerRunning && !options?.forceRestart) {
      toast.push({
        source: "user",
        kind: "info",
        title: tr("播放器正在运行"),
        message:
          tr("请在 mpv 窗口中进入章节菜单，然后点「截取当前菜单」。"),
      });
      return;
    }
    cancelThumbnailQueue(tr("启动菜单播放，已停止生成缩略图"));
    setMenuPlayBusy(true);
    beginSessionStart();
    try {
      if (sourceKind === "disc") {
        let isDvd = titles?.disc.mediaKind === "dvd";
        if (titles === null) {
          // R136：这里只是「播放菜单」前的兜底判型（用户动作是播放，不是显式「识别光盘」），
          // 传 allowSpti=false 保持免 UAC 文件系统回退；需要 SPTI 权威判型请到光盘页/硬件页识别。
          const info = await discProbeDrive(drive, false);
          if (!mountedRef.current) return;
          if (info.kind === "audioCd") {
            onDetectedAudioCd?.(drive);
            toast.push({
              source: "user",
              kind: "info",
              title: tr("{0} 检测到音乐 CD", formatDriveBadge(drive)),
              message: tr("已切换到音乐 CD 页面。"),
            });
            return;
          }
          if (info.kind !== "dvd" && info.kind !== "bluRay" && info.kind !== "uhdBluRay") {
            toast.push({
              source: "user",
              kind: "warn",
              title: tr("当前光盘不支持菜单播放"),
              message: info.detail || tr("请插入有效的蓝光、UHD 蓝光或 DVD 影碟。"),
            });
            return;
          }
          isDvd = info.kind === "dvd";
        }
        const { url, extraArgs } = discMenuPlan(drive, isDvd);
        await playerStop().catch(() => {});
        const mpvPath = await resolveMpvPath();
        const jreHome = isDvd ? null : await resolveJreHome();
        const env: PlayerEnv = {};
        if (!isDvd && jreHome !== null) env.JAVA_HOME = jreHome;
        const started = await playerStart({
          mpvExe: mpvPath ?? "",
          url,
          extraArgs,
          env: Object.keys(env).length > 0 ? env : null,
        });
        if (!mountedRef.current) return;
        noteSessionPid(started.pid);
        clearPreviewLocal();
        void refreshLeases();
        toast.push({
          source: "task",
          kind: "success",
          title: tr("已打开 {0} 原盘菜单", formatDriveBadge(drive)),
          message: tr("{0}（全屏模式，mpv 内按 F 可切窗口）", url),
        });
      } else {
        const rawPath = sourceValue.trim();
        const plan = await playerPlanLocalMedia(rawPath);
        await playerStop().catch(() => {});
        const mpvPath = await resolveMpvPath();
        const jreHome = plan.needsJavaHome ? await resolveJreHome() : null;
        const env: PlayerEnv = {};
        if (jreHome !== null) env.JAVA_HOME = jreHome;
        const started = await playerStart({
          mpvExe: mpvPath ?? "",
          url: plan.url,
          extraArgs: plan.extraArgs,
          env: Object.keys(env).length > 0 ? env : null,
        });
        if (!mountedRef.current) return;
        noteSessionPid(started.pid);
        clearPreviewLocal();
        toast.push({
          source: "task",
          kind: "success",
          title: tr("已启动播放：{0}", plan.label),
          message: plan.path,
        });
      }
    } catch (error) {
      const raw = toErrorMessage(error);
      toast.pushError(
        tr("启动菜单播放失败"),
        error,
        describeDriveLeaseError(raw) ?? describeLocalMediaError(raw) ?? undefined,
        "user",
      );
    } finally {
      endSessionStart();
      if (mountedRef.current) setMenuPlayBusy(false);
    }
  }, [
    beginSessionStart,
    cancelThumbnailQueue,
    clearPreviewLocal,
    drive,
    endSessionStart,
    menuPlayBusy,
    noteSessionPid,
    onDetectedAudioCd,
    playerRunning,
    refreshLeases,
    sourceKind,
    sourceReady,
    sourceValue,
    titles,
    toast,
  ]);

  const startBackup = useCallback(async () => {
    if (sourceKind !== "disc" || drive === "") {
      setBackupStartError(tr("[MAKEMKV_BACKUP_SOURCE_UNSUPPORTED] 整盘备份仅支持物理光盘。"));
      return;
    }
    const dest = backupDir.trim();
    if (!isAbsoluteMediaPath(dest)) {
      setBackupStartError(tr("[MAKEMKV_INVALID_DESTINATION] 请填写备份目录的完整路径（如 D:\\Backups\\Disc1）。"));
      return;
    }
    cancelThumbnailQueue(tr("开始整盘备份，已停止生成缩略图"));
    setBackupStartBusy(true);
    setBackupStartError(null);
    setBackupEjectNotice(null);
    setBackupLastFinished(null);
    setBackupTerminalEvent(null);
    resetBackupEvent();
    try {
      const startedDto = await makemkvBackupStart({
        sourceKind: "disc",
        path: drive,
        destination: dest,
        decrypt: backupDecrypt,
        hkStallSeconds: 35,
        hkAbortSeconds: failOnHkStall ? 120 : 0,
      });
      if (!mountedRef.current) return;
      backupJobIdRef.current = startedDto.jobId;
      setBackupJobId(startedDto.jobId);
      setBackupStarted(startedDto);
      setBackupDir("");
      toast.push({
        source: "task",
        kind: "success",
        title: tr("BDMV 原盘备份已启动"),
        message: `${startedDto.source} → ${startedDto.destination}${startedDto.decrypt ? tr("（已开启解密）") : ""}`,
      });
      void syncBackupStatus(startedDto.jobId);
    } catch (error) {
      if (!mountedRef.current) return;
      const raw = toErrorMessage(error);
      if (raw.startsWith("[DRIVE_BUSY]")) {
        setDriveConflict({ message: raw, drive, mode: "backup" });
      } else {
        setBackupStartError(raw);
        toast.pushError(tr("整盘备份启动失败"), error, describeMakemkvCliError(raw) ?? undefined, "user");
      }
    } finally {
      if (mountedRef.current) setBackupStartBusy(false);
    }
  }, [
    backupDecrypt,
    cancelThumbnailQueue,
    drive,
    failOnHkStall,
    backupDir,
    resetBackupEvent,
    sourceKind,
    syncBackupStatus,
    toast,
  ]);

  const cancelBackup = useCallback(async () => {
    const current = backupJobIdRef.current;
    if (current === null) return;
    setBackupCancelBusy(true);
    try {
      await makemkvBackupCancel(current);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消备份"),
        message: tr("正在终止 MakeMKV 进程；已写入的文件将原样保留。"),
      });
    } catch (error) {
      toast.pushError(tr("取消备份失败"), error, undefined, "user");
    } finally {
      if (mountedRef.current) setBackupCancelBusy(false);
    }
  }, [toast]);

  /** 冲突弹窗：「先停止播放并继续」→ player_stop 后重试抓取或原盘备份。 */
  const confirmStopPlaybackAndRetry = useCallback(async () => {
    if (driveConflict === null) return;
    const retryMode = driveConflict.mode ?? "mkv";
    setStopPlaybackBusy(true);
    try {
      await playerStop();
      clearPreviewLocal();
      void refreshLeases();
      setDriveConflict(null);
      if (retryMode === "backup") {
        await startBackup();
      } else {
        await startRip();
      }
    } catch (error) {
      toast.pushError(
        tr("停止播放失败"),
        error,
        describeDriveLeaseError(toErrorMessage(error)) ?? undefined,
        "user",
      );
    } finally {
      if (mountedRef.current) setStopPlaybackBusy(false);
    }
  }, [clearPreviewLocal, driveConflict, refreshLeases, startBackup, startRip, toast]);

  // ─── 插/弹盘事件：R124 按盘清理对应光驱状态（取消任务由 Provider 统一处理）────────
  useEffect(() => {
    if (discEvent === null || discEvent.seq === handledDiscEventSeqRef.current) return;
    handledDiscEventSeqRef.current = discEvent.seq;
    const event = discEvent.event;
    const eventKey = driveScopeKey(event.drive);
    if (eventKey === null) return;
    if (event.kind === "ejected") {
      thumbDiscReads.current.delete(eventKey);
      setChapterDiscRevisions((previous) => ({ ...previous, [eventKey]: discEvent.seq }));
      // R124：真正 ejected 只清对应盘（其它光驱探测/标题完全不受影响）。
      dispatchProbe({ type: "eject", key: eventKey });
      // R125：只清对应盘的抓取任务视图（其它盘并行任务/结果不受影响）。
      dispatchRipJobs({ type: "eject", key: eventKey, now: Date.now() });
      if (scopeKeyRef.current === eventKey) {
        // R110：弹盘 → 取消缩略图队列并清空（不能继续对已弹出的盘抽帧）。
        resetThumbnails(tr("光盘已弹出，缩略图队列已清空"));
        setHkDismissed(false);
      }
      // R109：该盘预览随弹盘结束（Provider 会安全 player_stop；这里只清本地预览态）。
      if (previewRef.current?.occupiedDrive === event.drive) {
        clearPreviewLocal(tr("光盘已弹出，预览已停止。"));
        void refreshLeases();
      }
      return;
    }
    // R123：探测成功后的重复 inserted/updated（常见于探测期间 watcher 布防/解除后的补发）
    // 不代表换盘：真正换盘一定先有 ejected，而 ejected 分支只清对应盘。
    // 该盘已有标题/正在探测时忽略这类事件，避免把刚成功/进行中的探测误标为「光盘已变化」。
    const eventScope = getDiscProbeScope(probeStatesRef.current, eventKey);
    if (event.kind === "inserted" && eventScope.status === "idle" && eventScope.notice !== null) {
      dispatchProbe({ type: "clearNotice", key: eventKey });
    }
  }, [clearPreviewLocal, discEvent, refreshLeases, resetThumbnails]);


  // ─── 派生状态 ────────────────────────────────────────────────────────
  const active = jobId !== null && terminalEvent === null;
  /**
   * 左下角跨页常驻当前任务的速度、进度和停止按钮。
   * 同一任务的「停止」与实时速率不在本页重复渲染，避免同屏两个停止入口；
   * 页内保留阶段/百分比/逐标题进度/消息/结果/错误/输出目录等细节。
   */
  const globalRip = globalMonitor?.activeRips.find((job) => job.kind === "bdRip" && job.jobId === jobId);
  const globalBackup = globalMonitor?.activeRips.find((job) => job.kind === "backup" && job.jobId === backupJobId);
  /** R125：实时事件已由 reducer 按作用域隔离（ripJob.progress）；重挂时回退 active 快照。 */
  const liveEvent = ripJob.progress;
  const displayEvent =
    liveEvent ??
    (activeSnapshot !== null && activeSnapshot.jobId === jobId ? activeSnapshot : null);
  const displayPhase = displayEvent?.phase ?? "starting";
  const displayPercent = displayEvent?.percent ?? 0;
  const displayMessage = displayEvent?.message ?? tr("等待进度更新…");
  const displayTitleId = displayEvent?.titleId ?? null;
  const displayTitleIndex = displayEvent?.titleIndex ?? null;
  const displayTitleCount = displayEvent?.titleCount ?? null;
  const displayTitlePercent = liveEvent?.titlePercent ?? null;
  const displayHkStalled = displayEvent?.hkStalled ?? false;
  /** R64：任意停滞（HK 或通用）与类别（旧后端快照可能缺字段 → 视为未停滞）。 */
  const displayStalled = displayEvent?.stalled ?? false;
  const displayStallKind = displayEvent?.stallKind ?? null;
  const displayStalledSeconds = displayEvent?.stalledSeconds ?? null;
  // R95：自动重试轮次/失败分类（首轮 round=0；老后端快照可能缺字段 → 视为未重试）。
  const displayRound = displayEvent?.round ?? 0;
  const displayMaxRounds = displayEvent?.maxRounds ?? 0;
  const displayErrorKind = displayEvent?.errorKind ?? null;
  const displayRetryable = displayEvent?.retryable ?? false;

  // ─── R133：抓取速度统计（x / MB/s / 已用 / 剩余；纯函数 + 3s 滚动平滑）──────
  /** 已用时间起点（事件无 startedAt：用 start 返回值/状态快照补记的 map）。 */
  const ripStartedAtMs =
    jobId === null
      ? null
      : (ripStartedAtByJobRef.current.get(jobId) ??
        parseRipStartedAtMs(activeSnapshot?.startedAt ?? null));
  const ripTerminal = terminalEvent !== null;
  /** R133：终态隐藏速度/ETA，只保留结果总耗时（`result.elapsedMs` 优先）。 */
  const ripRate = useRipRate({
    jobId: globalRip && !ripTerminal ? null : jobId,
    mediaKind: ripJob.rate?.mediaKind ?? "unknown",
    phase: displayPhase,
    terminal: ripTerminal,
    startedAtMs: ripStartedAtMs,
    percent: displayPercent,
    round: displayRound,
    totalBytes: displayRound === 0 ? ripJob.rate?.totalBytes : null,
    titleSizes: displayRound === 0 ? ripJob.rate?.titleSizes : undefined,
    terminalElapsedMs:
      ripTerminal && last !== null && last.jobId === jobId
        ? (last.result?.elapsedMs ?? null)
        : null,
    stalled: !ripTerminal && displayStalled,
  });
  /**
   * R70 Minor 9：当前任务**真实生效**的停滞主动终止阈值（秒；`null` = 已关闭）。
   * 页面重挂后本地 `failOnHkStall` 会被重置为默认 true，与活动任务实际配置可能不一致
   * （用户在启动时关闭了自动终止）→ 以 `active.stallAbortSeconds` 为准，避免停滞横幅
   * 文案误报「将继续到 120s 自动终止」。
   */
  const activeStallAbortSeconds =
    activeSnapshot !== null && activeSnapshot.jobId === jobId
      ? activeSnapshot.stallAbortSeconds
      : failOnHkStall
        ? 120
        : null;
  /** R64：通用停滞（非 HK）横幅；HK 停滞仍由下方 hkModel 展示 HK 文案。 */
  const genericStallModel = useMemo(() => {
    if (hkDismissed) return null;
    if (!displayStalled || displayStallKind === "hk") return null;
    return genericStallBannerModel({
      silentSeconds: displayStalledSeconds,
      // 与活动任务配置一致（`null` = hkAbortSeconds=0 已关闭主动失败，只标记横幅）。
      hkFailTimeoutSeconds: activeStallAbortSeconds,
    });
  }, [uiLanguage(),
    hkDismissed,
    displayStalled,
    displayStallKind,
    displayStalledSeconds,
    activeStallAbortSeconds,
  ]);
  const hkModel = useMemo(() => {
    if (hkDismissed) return null;
    // R63 Major 8：实时停滞事件也要带可复制 hosts 片段（旧实现 workaroundHosts=null，
    // 与错误文案「请按页面上方横幅」矛盾）。
    const liveStalled: BdHkDownloadDto | null = displayHkStalled
      ? {
          attempted: true,
          failed: false,
          stalled: true,
          stallSeen: true,
          downloading: false,
          silentSeconds: null,
          message: displayMessage,
          guidance: null,
          workaroundHosts: HK_HOSTS_WORKAROUND,
        }
      : null;
    // R63 Major 8：「读取视频列表」失败为 [MAKEMKV_HK_STALLED]/[MAKEMKV_HK_UNAVAILABLE]
    // 时同样弹出含 workaround 的 HK 横幅（旧实现只有错误红框）。
    const titleErrorCode = titlesError === null ? null : bdRipErrorCode(titlesError);
    const titleHkError: BdHkDownloadDto | null =
      titleErrorCode === "MAKEMKV_HK_STALLED" || titleErrorCode === "MAKEMKV_HK_UNAVAILABLE"
        ? {
            attempted: true,
            failed: false,
            stalled: true,
            stallSeen: true,
            downloading: false,
            silentSeconds: null,
            message: titlesError,
            guidance: titlesError,
            workaroundHosts: HK_HOSTS_WORKAROUND,
          }
        : null;
    const merged = strongestHk(
      // R61：探测期间的实时 HK 状态（不再等 info 结束；R124：取当前光驱作用域的 HK）。
      probeHk,
      titles?.hk,
      last?.result?.hk,
      last?.error !== null && last?.error !== undefined ? hkFromError(last.error) : null,
      liveStalled,
      titleHkError,
    );
    return merged === null ? null : hkBannerModel(merged);
  }, [uiLanguage(),
    hkDismissed,
    probeHk,
    titles,
    last,
    displayHkStalled,
    displayMessage,
    titlesError,
  ]);

  // R81：来源/租约/绑定判定（disc 用盘符租约；iso/file/disc index 不占租约）。
  const selectedLease =
    sourceKind === "disc" && drive !== "" ? leasesByDrive.get(drive) : undefined;
  const selectedCount = allMode ? (titles?.titles.length ?? 0) : selected.size;
  /**
   * R117/R118：最近一次标题探测的尝试/自动重试/salvage/kill 未确认诊断。
   * 字段缺省（旧后端/缓存路径）时显示「未知」，不补造 0/false。
   */
  const probeRetryInfo = titles !== null ? discProbeRetryDiagnostics(titles) : null;
  /**
   * R120：疑似残留占用记录（属主进程已退出 / 盘符已不是光驱）。仅诊断展示，应用**不会**
   * 自动释放租约或强杀其它进程；给复制诊断 + 刷新快照入口，由用户确认后自行处理。
   */
  const staleLeases = leases.filter((lease) => lease.stale);
  const staleLeaseDiagnostics =
    staleLeases.length === 0
      ? ""
      : [
          tr("Blushift 设备占用诊断"),
          ...staleLeases.map(
            (lease) =>
              tr("{0} {1} · 已持续 {2}s", formatDriveBadge(lease.drive), lease.kindLabel, lease.heldForSeconds) +
              ` · pid=${lease.pid ?? "—"} · jobId=${lease.jobId ?? "—"}` +
              tr(" · 原因：{0}", lease.staleReason ?? tr("疑似残留占用记录")),
          ),
        ].join("\n");
  const expectedSource =
    sourceKind === "disc" ? null : expectedRobotSource(sourceKind, sourceValue);
  const boundToSource =
    titles !== null &&
    (sourceKind === "disc"
      ? titles.drive === drive
      : expectedSource === null || robotSourceMatches(expectedSource, titles.source));
  const canStart =
    sourceReady &&
    isAbsoluteMediaPath(outputDir) &&
    !startBusy &&
    !active &&
    selectedCount > 0 &&
    boundToSource &&
    // R109：预览启动/停止在途时暂停抓取启动，避免播放/抓取租约交叉申请造成竞态。
    previewBusy === null;
  const startBlock = (() => {
    // 启动/收尾中的租约属于本页自己的任务：不能误报「被别的蓝光抓取占用」。
    if (startBusy) return null;
    if (active) return tr("已有抓取任务正在运行，请等待完成或先取消。");
    if (previewBusy !== null) {
      return previewBusy.kind === "starting"
        ? tr("正在启动预览，请稍候。")
        : tr("正在停止预览，请稍候。");
    }
    if (!sourceReady) {
      return sourceKind === "disc"
        ? tr("请先选择光驱，或改用 ISO / BDMV 文件夹。")
        : tr("请先填写{0}路径。", makemkvSourceKindLabel(sourceKind));
    }
    if (selectedLease !== undefined && jobId === null) {
      return tr("光驱 {0} 正被「{1}」占用，请等待完成或先停止播放。", formatDriveBadge(drive), selectedLease.kindLabel);
    }
    if (!boundToSource) {
      return titles === null
        ? tr("请先读取视频列表。")
        : sourceKind === "disc"
          ? tr("标题列表属于光驱 {0}，与当前光驱 {1} 不一致，请重新读取。", titles.drive !== null ? formatDriveBadge(titles.drive) : "?", formatDriveBadge(drive))
          : tr("标题列表来源 {0} 与当前来源不一致，请重新读取。", titles.source);
    }
    if (selectedCount === 0) {
      return tr("请至少勾选一个标题，或勾选「抓取全部标题」。");
    }
    if (!isAbsoluteMediaPath(outputDir)) return tr("请选择文件夹，或输入完整路径。");
    return null;
  })();

  // ─── R109：预览按钮禁用原因 / 启动 / mpv 退出清理 ─────────────────────
  const previewBlockedReason = (() => {
    if (preview !== null) return null; // 各行按「本行停止 / 其它行禁用」单独判定
    if (previewBusy !== null) {
      return previewBusy.kind === "starting" ? tr("正在启动预览，请稍候。") : tr("正在停止预览，请稍候。");
    }
    if (!sourceReady) return tr("请先选择或填写媒体来源后再预览。");
    if (!boundToSource) {
      return titles === null
        ? tr("请先读取视频列表后再预览。")
        : tr("标题列表与当前来源不一致，请重新读取后再预览。");
    }
    if (active) return tr("抓取任务进行中，请等待完成或取消后再预览。");
    if (titlesBusy) return tr("正在读取视频列表，请等待完成后再预览。");
    if (startBusy) return tr("正在启动抓取，请稍候。");
    if (selectedLease !== undefined && selectedLease.kind !== "playback") {
      return tr("光驱 {0} 正被「{1}」占用，请等待结束后再预览。", formatDriveBadge(drive), selectedLease.kindLabel);
    }
    if (sourceKind === "dev") {
      const letter = devDeviceLetter(sourceValue);
      const lease = letter === null ? undefined : leasesByDrive.get(letter);
      if (lease !== undefined && lease.kind !== "playback") {
        return tr("设备 {0} 正被「{1}」占用，请等待结束后再预览。", formatDriveBadge(letter), lease.kindLabel);
      }
    }
    return null;
  })();

  /** 启动单标题预览：先停旧会话 → `player_start`（窗口模式）→ 记录 pid / 租约占用。 */
  const startPreview = useCallback(
    async (title: { id: number; sourceMpls: number | null }) => {
      if (previewBlockedReason !== null || previewRef.current !== null) return;
      if (titles === null) return;
      const planResult = titlePreviewPlan({
        sourceKind,
        drive,
        sourceValue,
        mediaKind: titles.disc.mediaKind,
        sourceMpls: title.sourceMpls,
        titleId: title.id,
      });
      if (!planResult.ok) {
        setPreviewError(planResult.reason);
        return;
      }
      const plan = planResult.plan;
      cancelThumbnailQueue(tr("开始播放，已停止生成预览图"));
      const opSeq = ++previewOpSeqRef.current;
      setPreviewError(null);
      setPreviewNotice(null);
      setPreviewBusySync({ kind: "starting", titleId: title.id });
      // 标记「新会话启动中」：旧会话被关闭产生的 exit 不弹“mpv 已退出”toast。
      beginSessionStart();
      try {
        // 任务要求：启动前若已有预览/播放，先停止旧会话（`player_stop` 幂等）。
        await playerStop();
        if (opSeq !== previewOpSeqRef.current) return;
        const status = await playerStart({ url: plan.url, extraArgs: plan.extraArgs });
        if (opSeq !== previewOpSeqRef.current) {
          // 已被切盘/切来源/卸载作废：回收刚启动的会话，避免后台残留预览窗口。
          await playerStop().catch(() => {});
          return;
        }
        if (!status.running || status.pid === null) {
          const tail =
            status.logTail.length > 0
              ? tr("\nmpv 日志尾部：\n{0}", status.logTail.slice(-8).join("\n"))
              : "";
          const message = tr("[PREVIEW_EXITED] mpv 启动后立即退出（退出码 {0}）。{1}", status.exitCode ?? tr("未知"), tail);
          setPreviewError(message);
          toast.pushError(
            tr("预览启动失败"),
            message,
            describeTitlePreviewError(message) ?? undefined,
            "user",
          );
          return;
        }
        noteSessionPid(status.pid);
        applyPreview({
          titleId: title.id,
          pid: status.pid,
          url: plan.url,
          occupiedDrive: plan.occupiedDrive,
        });
        void refreshLeases();
        const leaseNote =
          plan.occupiedDrive !== null
            ? tr("预览物理光盘会临时占用光驱 {0}，期间无法对同一光驱读取或抓取。", formatDriveBadge(plan.occupiedDrive))
            : tr("ISO / BDMV 文件夹来源不占用物理光驱。");
        const decryptNote =
          plan.kind !== "bd"
            ? null
            : libmmbd === null
              ? tr("libmmbd 状态未知，加密蓝光可能无法预览，请到「运行环境」页安装。")
              : libmmbd.state === "ok"
                ? tr("libmmbd 已部署。")
                : tr("libmmbd 不可用（{0}），加密蓝光可能无法预览，请到「运行环境」页安装。", libmmbd.detail);
        toast.push({
          source: "task",
          kind: "success",
          title: tr("预览已启动：标题 #{0}", title.id),
          message: tr("{0}（mpv 窗口模式）", plan.url),
          detail: [
            leaseNote,
            tr("关闭 mpv 窗口或点击「■ 停止」即可释放光驱，确认内容后再勾选抓取。"),
            ...(decryptNote !== null ? [decryptNote] : []),
          ].join("\n"),
        });
      } catch (error) {
        if (opSeq !== previewOpSeqRef.current) return;
        const raw = toErrorMessage(error);
        setPreviewError(raw);
        toast.pushError(tr("预览启动失败"), error, describeTitlePreviewError(raw) ?? undefined, "user");
      } finally {
        endSessionStart();
        if (opSeq === previewOpSeqRef.current) setPreviewBusySync(null);
      }
    },
    [
      applyPreview,
      beginSessionStart,
      cancelThumbnailQueue,
      drive,
      endSessionStart,
      libmmbd,
      noteSessionPid,
      previewBlockedReason,
      refreshLeases,
      setPreviewBusySync,
      sourceKind,
      sourceValue,
      titles,
      toast,
    ],
  );

  /**
   * 轮询兜底：mpv 自主退出（用户关窗）/崩溃/被其它页面替换后清本地预览态。
   *
   * 事件优先（下方 `exit` 事件立即清状态）；这里只做兜底轮询。D8 最小化：预览运行期间
   * OpticalHub 已有 1s `player_status` 轮询，本页兜底降到 3s，避免两路 1s 双轮询。
   */
  useEffect(() => {
    if (preview === null) return;
    const pid = preview.pid;
    let disposed = false;
    const check = async () => {
      try {
        const status = await playerStatus();
        if (disposed) return;
        if (status.running && status.pid === pid) return;
        disposed = true;
        clearPreviewLocal(
          tr("预览已结束，光驱已释放。"),
        );
        void refreshLeases();
      } catch {
        // player_status 读取失败不改变预览态；下一次轮询重试。
      }
    };
    void check();
    const timer = window.setInterval(() => {
      void check();
    }, 3000);
    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, [clearPreviewLocal, preview, refreshLeases]);

  // 事件优先：收到当前会话的 exit 立即清状态（pid 过滤避免旧会话迟到事件驱动 UI）。
  useEffect(() => {
    if (preview === null || playerEventTick === null) return;
    const event = playerEventTick.event;
    if (event.kind !== "exit" || event.pid !== preview.pid) return;
    clearPreviewLocal(tr("预览已结束，光驱已释放。"));
    void refreshLeases();
  }, [clearPreviewLocal, playerEventTick, preview, refreshLeases]);

  // R108：Bangumi 搜索预填（只预填不自动搜索）——光盘名 → 首个勾选标题名 → 首个标题名。
  const language = uiLanguage();
  const identity = useMemo(() => discIdentity(titles?.guide, language), [titles, language]);
  const guide = useMemo(() => guideOptions(titles?.guide), [titles, language]);
  const bangumiPrefill = useMemo(() => {
    const discName = identity.keyword || titles?.disc.name?.trim() || "";
    if (discName !== "") return discName;
    if (titles === null) return "";
    const candidates = allMode
      ? titles.titles
      : titles.titles.filter((title) => selected.has(title.id));
    const named = candidates.find((title) => (title.name ?? "").trim() !== "");
    return (named?.name ?? "").trim();
  }, [allMode, selected, titles, identity.keyword]);

  const chapterOcrSource = useMemo(
    () => resolveChapterScanSource({ sourceKind, drive, sourceValue, webUi: isWebUi }),
    [sourceKind, drive, sourceValue, isWebUi],
  );
  const chapterSourceScope = JSON.stringify([scopeKey, chapterDiscRevisions[scopeKey], titles?.guide?.layoutKey]);
  const ripResult = last?.result ?? null;
  const layoutAtStart = last && capturedLayout.current.get(last.jobId);
  const resultSourceMatches = ripResult !== null && (!titles?.guide || layoutAtStart === titles.guide.layoutKey)
    && (sourceKind === "disc"
    ? driveScopeKey(ripResult.drive) === scopeKey
    : expectedSource !== null && robotSourceMatches(expectedSource, ripResult.source));
  const currentChapterTitles = boundToSource ? titles?.titles ?? null : null;
  const resultChapterTitles = resultSourceMatches ? currentChapterTitles : null;
  const resultChapterSourceReason = chapterOcrSource.reason ?? (resultSourceMatches
    ? null
    : tr("请切换到抓取该 MKV 时使用的光盘、ISO 或 BDMV 目录。"));
  const chapterOcrTargets = useMemo(() => {
    const rows = chapterOcrMkvRows({
      outputs: ripResult?.outputs ?? [],
      titleAttempts: ripResult?.titleAttempts,
      titles: resultChapterTitles,
    });
    return new Map(rows.map((row) => [row.mkvPath, row.target]));
  }, [ripResult, resultChapterTitles]);
  const episodeTargets = useMemo(() => {
    if (active || !ripResult?.outputs.length) return [];
    const rows = ripEpisodeTargets(ripResult.outputs, chapterOcrTargets, ripResult.titleAttempts ?? [],
      ripResult.status !== "success" || ripResult.pendingTitles.length > 0, resultChapterTitles ?? []);
    return resultChapterTitles ? guidedTargets(rows, titles?.guide?.matches, titles?.guide?.groups) : rows;
  }, [active, chapterOcrTargets, resultChapterTitles, ripResult, titles]);
  /** 当前展开 OCR 卡的行（`null` = 全部收起；同时只展开一行，避免重复 OCR 会话/误写）。 */
  const [chapterOcrOpenPath, setChapterOcrOpenPath] = useState<string | null>(null);
  /**
   * 已经挂载过章节命名卡的行路径：同一抓取任务内切换行只隐藏、不卸载，
   * 保留截图、OCR 结果与手动校对（新任务才整体重置）。
   */
  const [chapterOcrMountedPaths, setChapterOcrMountedPaths] = useState<ReadonlySet<string>>(
    () => new Set<string>(),
  );
  /** 每行章节命名卡状态（表格内显示「编辑中 / 已写入 N 章」）。 */
  const [chapterOcrStatuses, setChapterOcrStatuses] = useState<
    Record<string, ChapterOcrCardStatus>
  >({});
  /**
   * Wave C：结果行「按 MPLS 分割」卡。与章节命名互斥展开：
   * 打开分割自动收起同一行的章节命名，反之亦然；已挂载的卡保持挂载保活。
   */
  const [mkvSplitOpenPath, setMkvSplitOpenPath] = useState<string | null>(null);
  const [mkvSplitMountedPaths, setMkvSplitMountedPaths] = useState<ReadonlySet<string>>(
    () => new Set<string>(),
  );
  const [mkvSplitStatuses, setMkvSplitStatuses] = useState<Record<string, MkvSplitCardStatus>>(
    {},
  );
  /**
   * 统一「已有 MKV 后期工具」抽屉（无损拆分 / 菜单 OCR 章节命名）：
   * 默认收起；首次展开只挂载当前标签页，切换标签页时首次进入才挂载，
   * 未使用时零挂载开销（无需先跑一次新抓取）。
   */
  const [standaloneMkv, setStandaloneMkv] = useState("");
  const [standaloneToolsOpen, setStandaloneToolsOpen] = useState(false);
  const [standaloneToolsTab, setStandaloneToolsTab] = useState<"split" | "chapter">(
    "split",
  );
  const [standaloneSplitMounted, setStandaloneSplitMounted] = useState(false);
  const [standaloneChapterMounted, setStandaloneChapterMounted] = useState(false);
  // 章节扫描来源不可用（或切换为不支持的类型）→ 收起并卸载独立工具卡。
  useEffect(() => {
    if (chapterOcrSource.supported) return;
    setStandaloneToolsOpen(false);
    setStandaloneMkv("");
    setStandaloneToolsTab("split");
    setStandaloneSplitMounted(false);
    setStandaloneChapterMounted(false);
  }, [chapterOcrSource.supported]);
  // 新抓取结果 → 收起并丢弃旧任务的卡（旧产物路径可能已不存在）；同一任务内保持挂载。
  useEffect(() => {
    setChapterOcrOpenPath(null);
    setChapterOcrMountedPaths(new Set<string>());
    setChapterOcrStatuses({});
    setMkvSplitOpenPath(null);
    setMkvSplitMountedPaths(new Set<string>());
    setMkvSplitStatuses({});
  }, [last?.jobId]);
  /** 章节命名卡状态：浅比较后写回，避免卡内 effect 触发无意义重渲染。 */
  const setChapterRowStatus = useCallback(
    (path: string, nextStatus: ChapterOcrCardStatus) => {
      setChapterOcrStatuses((prev) => {
        const existing = prev[path];
        if (
          existing !== undefined &&
          existing.state === nextStatus.state &&
          existing.activeCount === nextStatus.activeCount &&
          existing.appliedCount === nextStatus.appliedCount
        ) {
          return prev;
        }
        return { ...prev, [path]: nextStatus };
      });
    },
    [],
  );
  /** 分割卡状态：同样浅比较，仅在 state / outputCount 真正变化时更新。 */
  const setMkvSplitRowStatus = useCallback(
    (path: string, nextStatus: MkvSplitCardStatus) => {
      setMkvSplitStatuses((prev) => {
        const existing = prev[path];
        if (
          existing !== undefined &&
          existing.state === nextStatus.state &&
          existing.outputCount === nextStatus.outputCount
        ) {
          return prev;
        }
        return { ...prev, [path]: nextStatus };
      });
    },
    [],
  );
  /** 展开/收起某行的章节命名卡；首次展开才挂载，同时收起该行分割卡。 */
  const toggleChapterOcrRow = useCallback((path: string) => {
    setChapterOcrMountedPaths((prev) => {
      if (prev.has(path)) return prev;
      const next = new Set(prev);
      next.add(path);
      return next;
    });
    setMkvSplitOpenPath(null);
    setChapterOcrOpenPath((previous) => (previous === path ? null : path));
  }, []);
  /** 展开/收起某行的 MPLS 分割卡；首次展开才挂载，同时收起该行章节命名。 */
  const toggleMkvSplitRow = useCallback((path: string) => {
    setMkvSplitMountedPaths((prev) => {
      if (prev.has(path)) return prev;
      const next = new Set(prev);
      next.add(path);
      return next;
    });
    setChapterOcrOpenPath(null);
    setMkvSplitOpenPath((previous) => (previous === path ? null : path));
  }, []);
  const notifyChapterOcr = useCallback(
    (kind: "success" | "warn" | "error", title: string, message: string) => {
      toast.push({ source: "task", kind, title, message });
    },
    [toast],
  );
  /** 一键打开输出目录（后端只校验/打开应用产出的目录；失败收敛为可关闭提示）。 */
  const openOutputDirSafe = useCallback(
    async (dir: string | null | undefined) => {
      if (typeof dir !== "string" || dir.trim() === "") return;
      try {
        const message = await openOutputDir(dir);
        toast.push({ source: "user", kind: "success", title: tr("已打开输出目录"), message });
      } catch (error) {
        toast.pushError(tr("无法打开输出目录"), error, undefined, "user");
      }
    },
    [toast],
  );

  const toggleTitle = (id: number) => {
    const next = new Set(selected);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    dispatchProbe({ type: "select", key: scopeKey, selected: next });
  };
  const toggleAllTitles = () => {
    if (titles === null) return;
    if (allMode) setAllFor(null);
    dispatchProbe({
      type: "select",
      key: scopeKey,
      selected:
        allMode || selected.size === titles.titles.length
          ? new Set<number>()
          : new Set(titles.titles.map((title) => title.id)),
    });
  };
  const { longest: longestDurationTitle, features: featureLengthTitleIds } = useMemo(
    () => titleChoices(titles?.titles ?? []),
    [titles],
  );
  const selectGuide = (ids: number[]) => {
    if (!titles || active || !boundToSource) return;
    const available = new Set(titles.titles.filter((t) => !t.suspectedFake).map((t) => t.id));
    if (!ids.length || !ids.every((id) => available.has(id))) return;
    if (allMode) setAllFor(null);
    dispatchProbe({ type: "select", key: scopeKey, selected: new Set(ids) });
  };
  const selectMainTitleOnly = () => {
    if (longestDurationTitle === null || active) return;
    if (allMode) setAllFor(null);
    dispatchProbe({
      type: "select",
      key: scopeKey,
      selected: new Set<number>([longestDurationTitle.id]),
    });
  };
  const selectFeatureTitles = () => {
    if (featureLengthTitleIds.length === 0 || active) return;
    if (allMode) setAllFor(null);
    dispatchProbe({
      type: "select",
      key: scopeKey,
      selected: new Set<number>(featureLengthTitleIds),
    });
  };

  // 弹盘时若当前整盘备份绑定该盘，给出明确保留未完成文件的提示
  useEffect(() => {
    if (discEvent === null || discEvent.event.kind !== "ejected") return;
    const activeBackupDrive = backupStatus?.active?.drive ?? backupStarted?.drive ?? null;
    if (activeBackupDrive !== null && activeBackupDrive === discEvent.event.drive) {
      setBackupEjectNotice(
        tr("光驱 {0} 已弹盘，整盘备份已中止，已写入的文件已保留。", formatDriveBadge(activeBackupDrive)),
      );
    }
  }, [backupStarted, backupStatus, discEvent]);

  const backupActiveSnap = backupStatus?.active ?? null;
  const backupRunning = backupJobId !== null && backupTerminalEvent === null;
  const backupActiveDrive = backupActiveSnap?.drive ?? backupStarted?.drive ?? null;
  const backupRunningHere =
    backupRunning &&
    sourceKind === "disc" &&
    (backupActiveDrive === null || backupActiveDrive === drive);
  const backupRunningOther =
    backupRunning &&
    backupActiveDrive !== null &&
    (sourceKind !== "disc" || backupActiveDrive !== drive);
  const backupDisplayEvent =
    backupLiveEvent !== null && (backupJobId === null || backupLiveEvent.jobId === backupJobId)
      ? backupLiveEvent
      : null;
  const backupDisplayPhase =
    backupDisplayEvent?.phase ?? backupActiveSnap?.phase ?? (backupRunning ? "starting" : null);
  const backupDisplayPercent = (() => {
    const raw = backupDisplayEvent?.percent ?? backupActiveSnap?.percent ?? 0;
    return Number.isFinite(raw) ? Math.max(0, Math.min(100, Math.round(raw))) : 0;
  })();
  const backupDisplayMessage =
    backupDisplayEvent?.message ??
    backupActiveSnap?.message;
  const backupBlockReason = (() => {
    if (sourceKind !== "disc" || drive === "") {
      return tr("BDMV 整盘备份仅支持物理光盘。");
    }
    if (backupRunningHere) return tr("整盘备份正在进行中。");
    if (backupRunningOther) {
      return tr("整盘备份正由光驱 {0} 执行中（可先保存视频）。", formatDriveBadge(backupActiveDrive));
    }
    if (active) return tr("当前光驱正在抓取 MKV。");
    if (titlesBusy) return tr("当前光驱正在读取视频列表，请稍候。");
    if (selectedLease !== undefined && selectedLease.kind !== "playback") {
      return tr("光驱 {0} 正被「{1}」占用。", formatDriveBadge(drive), selectedLease.kindLabel);
    }
    if (!isAbsoluteMediaPath(backupDir)) {
      return tr("请选择保存备份的文件夹，或输入完整路径。");
    }
    return null;
  })();
  const saveFolder = exportMode === "mkv"
    ? outputDir
    : backupRunningHere ? backupActiveSnap?.destination ?? backupStarted?.destination ?? backupDir : backupDir;
  const canStartBackup = !backupStartBusy && backupBlockReason === null;
  const nonPlayLease =
    selectedLease !== undefined && selectedLease.kind !== "playback" ? selectedLease : undefined;

  const idleSource = !!sourceStart && exportMode === "mkv" && (!titles || closedList === titles) && !titlesBusy &&
    !active && !startBusy && !backupRunningHere && !backupStartBusy && !staleLeases.length;
  const simpleStart = idleSource && toolsFor !== scopeKey;
  const readDisabled = !sourceReady || titlesBusy || startBusy || active || backupRunningHere || selectedLease !== undefined;
  // 空路径已有占位提示，任务启动后已有进度区，避免重复显示同一状态。
  const showStartHint = exportMode === "mkv" && !active && titles !== null && startBlock !== null &&
    Boolean(outputDir.trim() || selectedCount === 0 || !boundToSource || selectedLease || previewBusy);
  const showBackupHint = exportMode === "backup" && backupBlockReason !== null && !backupRunningHere &&
    Boolean(backupDir.trim() || selectedLease || backupRunningOther || active || titlesBusy);
  const readHint = selectedLease
    ? tr("光驱 {0} 正被「{1}」占用", formatDriveBadge(drive), selectedLease.kindLabel)
    : tr("读取视频列表，选择后再保存");
  const discSource = externalSource?.mode === "disc";
  const backupSetup = discSource && exportMode === "backup" && !active && !titlesBusy &&
    !backupRunningHere && !staleLeases.length;
  const localVideo = externalSource?.mode === "nonDisc" && sharedLocalSource.kind === "file";
  const choosingVideos = !!sourceStart && exportMode === "mkv" && !!titles && !titlesBusy && !simpleStart;
  const hideExtraTools = simpleStart || exportMode === "backup" || titlesBusy ||
    (choosingVideos && !showAdvRipOpts && !standaloneToolsOpen);

  const thumbRanked = useMemo(
    () => titles && thumbBase ? rankedThumbnailTitles(titles, selected, allMode) : [],
    [titles, thumbBase, selected, allMode],
  );
  const thumbRankedRef = useRef(thumbRanked);
  thumbRankedRef.current = thumbRanked;
  const thumbReadyIds = useMemo(() => new Set(
    Object.entries(thumbFrames).filter(([, frame]) => frame.status === "ready").map(([id]) => Number(id)),
  ), [thumbFrames]);
  const quickThumbs = useMemo(() => missingThumbnailItems(thumbRanked, thumbReadyIds, "quick"), [thumbRanked, thumbReadyIds]);
  const allThumbs = useMemo(() => missingThumbnailItems(thumbRanked, thumbReadyIds, "all"), [thumbRanked, thumbReadyIds]);
  const thumbRunning = thumbQueue.state === "running" || thumbQueue.state === "paused";
  const thumbBlocked = active || startBusy || titlesBusy || backupStartBusy || backupRunningHere ||
    menuPlayBusy || playerRunning || preview !== null || previewBusy !== null || selectedLease !== undefined;
  const autoAllowed = thumbBase !== null && titles !== null && features.playback &&
    canAutoThumbnail(thumbBase, titles, isWebUi);

  // 先只读本机缓存，不等待播放器、不占用抽帧队列。切换列表/关闭/手动重抽立即作废旧请求。
  useEffect(() => {
    if (!thumbBase?.cacheKey || !titles || simpleStart) return;
    const generation = thumbGenerationRef.current;
    const ranked = thumbRankedRef.current;
    let disposed = false;
    const current = () => !disposed && generation === thumbGenerationRef.current;
    const restore = async () => {
      for (let i = 0; current() && i < ranked.length; i += THUMBNAIL_LOOKUP_SIZE) {
        const items = ranked.slice(i, i + THUMBNAIL_LOOKUP_SIZE).map((title) => toThumbnailItem(title));
        const result = await discTitleThumbnails({ ...thumbBase, items, cacheOnly: true });
        if (!current() || result.cancelled || result.sessionStarted) return;
        const hits = result.frames.filter((frame) => frame.cached && frame.dataUrl && !frame.error);
        if (hits.length) await finishThumbnails(items, hits, generation, false);
      }
      if (current() && autoAllowed && !thumbAutoTried.current.has(titles)) setThumbAutoReady(titles);
    };
    void restore().catch(() => {
      // 缓存服务不可用时保留手动入口，不把查询失败当成未命中并自动启动播放器。
    });
    return () => { disposed = true; };
  }, [thumbBase, titles, simpleStart, finishThumbnails, autoAllowed]);

  // 同一份标题列表只尝试一次，用户勾选变化时重新计时并按最新选择排序。
  useEffect(() => {
    if (thumbBlocked || simpleStart || !autoAllowed) {
      if (thumbBackgroundRef.current) cancelThumbnailQueue(tr("已停止自动生成预览图"));
      return;
    }
    if (!thumbBase || !titles || thumbAutoReady !== titles || thumbModal || thumbRunning) return;
    const generation = thumbGenerationRef.current;
    const timer = window.setTimeout(() => {
      const list = thumbListRef.current;
      if (generation !== thumbGenerationRef.current || thumbInFlightRef.current ||
          document.hidden || !list || list.closest("[hidden]") || thumbAutoTried.current.has(titles)) return;
      const items = missingThumbnailItems(thumbRanked, thumbReadyIds, "auto");
      if (!items.length) return;
      thumbAutoTried.current.add(titles);
      void runThumbnailBatch(items, tr("正在自动生成预览图"), thumbBase, true);
    }, THUMBNAIL_IDLE_MS);
    return () => window.clearTimeout(timer);
  }, [
    autoAllowed, cancelThumbnailQueue, runThumbnailBatch, simpleStart, thumbAutoReady, thumbBase,
    thumbBlocked, thumbModal, thumbRanked, thumbReadyIds, thumbRunning, titles,
  ]);

  return (
    <div className="bs-fit-page" aria-label={tr("影碟播放与抓取工作区")}
      data-rip-results={!!ripResult && !active && exportMode === "mkv" || undefined}>
      {/* 选片时保留保存操作。处理抓取结果时，保存栏随内容一起滚动。 */}
      <section hidden={simpleStart} className={`bs-command-deck rip-controls${backupSetup ? " backup-setup" : ""}`}
        data-choosing={choosingVideos && !showAdvRipOpts && !standaloneToolsOpen && !ripResult && !active || undefined}
        aria-label={tr("影碟控制与导出栏")}>
        {backupSetup && (
          <div className="bs-command-row">
            <h1>{tr("备份整盘")}</h1>
            <button type="button" className="btn ghost" disabled={backupStartBusy} onClick={() => setExportMode("mkv")}>
              {tr("返回")}
            </button>
          </div>
        )}
        <div className="bs-command-row" hidden={backupSetup}>
          {idleSource && !simpleStart && !titles && (
            <button type="button" className="btn ghost" onClick={() => setToolsFor(null)}>{tr("返回")}</button>
          )}
          {choosingVideos && <h1>{tr("保存视频")}</h1>}
          {!simpleStart && (discSource || sourceReady) && !choosingVideos && sourceStart?.primaryAction}
          {/* 若未由外层 OpticalHub 托管选盘，则展示本组件自带来源/光驱栏；若处于镜像槽位，则展示非光盘来源输入 */}
          {externalSource === undefined ? (
            <>
              <div className="segmented-control" role="group" aria-label={tr("媒体来源种类")}>
                {MAKEMKV_SOURCE_KINDS.map((spec) => (
                  <button
                    key={spec.kind}
                    type="button"
                    aria-pressed={spec.kind === sourceKind}
                    disabled={startBusy || active || backupRunningHere}
                    onClick={() => selectSourceKind(spec.kind)}
                  >
                    {spec.kind === "disc" ? tr("物理光盘") : spec.label}
                  </button>
                ))}
              </div>

              {sourceKind === "disc" ? (
                <div className="bs-inline-drives" role="group" aria-label={tr("光驱选择")}>
                  {drives === null && drivesError === null && (
                    <span className="muted">{tr("扫描光驱中…")}</span>
                  )}
                  {drives !== null && drives.length === 0 && (
                    <span className="muted">{tr("未检测到物理光驱（可改用 ISO / BDMV 文件夹）")}</span>
                  )}
                  {drives?.map((item) => {
                    const isActive = item.drive === drive;
                    const lease = leasesByDrive.get(item.drive);
                    const leaseNote =
                      lease === undefined
                        ? ""
                        : tr("（{0}中，已持续 {1}s{2}）", lease.kindLabel, lease.heldForSeconds, lease.stale ? tr("，疑似残留占用记录") : "");
                    return (
                      <button
                        key={item.drive}
                        type="button"
                        className={isActive ? "drive-chip selected" : "drive-chip"}
                        aria-pressed={isActive}
                        aria-label={tr("选择光驱 {0} {1}{2}", formatDriveBadge(item.drive), item.label ?? tr("无卷标"), leaseNote)}
                        onClick={() => selectDrive(item.drive)}
                        disabled={startBusy}
                      >
                        <span className="drive-letter">{formatDriveBadge(item.drive)}</span>
                        <span className="drive-label">{item.label ?? tr("无卷标")}</span>
                        {lease !== undefined && (
                          <span
                            className={`badge ${lease.stale ? "error" : "warn"}`}
                            title={
                              lease.stale
                                ? tr("{0}中 · 疑似残留：{1}", lease.kindLabel, lease.staleReason ?? tr("相关进程已退出"))
                                : tr("{0}中 · 已持续 {1}s", lease.kindLabel, lease.heldForSeconds)
                            }
                          >
                            {tr("正在{0}", lease.kindLabel)}
                          </span>
                        )}
                      </button>
                    );
                  })}
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => void refreshDrives()}
                    disabled={startBusy}
                  >
                    {tr("刷新光驱")}
                  </button>
                </div>
              ) : (
                <div className="bs-inline-source-input">
                  <input
                    id="bdrip-source-value"
                    type="text"
                    className="bs-text-input"
                    value={sourceValue}
                    placeholder={`${makemkvSourceKindSpec(sourceKind).valueLabel}：${makemkvSourceKindSpec(sourceKind).placeholder}`}
                    spellCheck={false}
                    autoComplete="off"
                    disabled={titlesBusy || startBusy || active}
                    aria-label={tr("{0}路径", makemkvSourceKindLabel(sourceKind))}
                    onChange={(event) => {
                      stopPreviewForSwitch(tr("已修改媒体来源"));
                      writeSharedSourceValue(sourceKind, event.target.value);
                    }}
                  />
                  {(sourceKind === "iso" || sourceKind === "file") && (
                    <button
                      type="button"
                      className="btn small ghost"
                      disabled={titlesBusy || startBusy || active}
                      title={
                        sourceKind === "iso"
                          ? tr("选择 ISO 镜像")
                          : tr("选择 BDMV / VIDEO_TS 目录")
                      }
                      onClick={() => void browseSourceValue()}
                    >
                      {tr("浏览…")}
                    </button>
                  )}
                </div>
              )}
            </>
          ) : externalSource.mode === "nonDisc" ? (
            <>
              <div className="segmented-control" role="group" aria-label={tr("镜像与目录类型")}>
                {MAKEMKV_SOURCE_KINDS.filter((s) => s.kind !== "disc").map((spec) => (
                  <button
                    key={spec.kind}
                    type="button"
                    aria-pressed={spec.kind === sourceKind}
                    disabled={startBusy || active}
                    onClick={() => selectSourceKind(spec.kind)}
                  >
                    {spec.label}
                  </button>
                ))}
              </div>
              {sourceKind === "dev" && drives !== null && drives.length > 0 && (
                <div className="mkv-drive-quick" role="group" aria-label={tr("可用盘符快捷选择")}>
                  {drives.map((item) => (
                    <button
                      key={item.drive}
                      type="button"
                      className="btn small ghost"
                      disabled={titlesBusy || startBusy || active}
                      onClick={() => {
                        stopPreviewForSwitch(tr("已切换设备来源"));
                        writeSharedSourceValue("dev", formatDriveBadge(item.drive));
                      }}
                    >
                      {formatDriveBadge(item.drive)}
                    </button>
                  ))}
                </div>
              )}
            </>
          ) : null}
          {externalSource?.mode !== "nonDisc" && !choosingVideos && (
            <div className="bs-export-mode-switch" role="radiogroup" aria-label={tr("导出模式")}>
              <button
                type="button"
                role="radio"
                aria-checked={exportMode === "mkv"}
                className={`bs-export-seg ${exportMode === "mkv" ? "is-active" : ""}`}
                onClick={() => setExportMode("mkv")}
              >
                {tr("保存视频")}
              </button>
              <button
                type="button"
                role="radio"
                aria-checked={exportMode === "backup"}
                className={`bs-export-seg ${exportMode === "backup" ? "is-active" : ""}`}
                disabled={sourceKind !== "disc"}
                title={
                  sourceKind !== "disc"
                    ? tr("整盘备份仅支持物理光盘")
                    : tr("完整备份光盘目录结构")
                }
                onClick={() => setExportMode("backup")}
              >
                {tr("备份整盘")}
              </button>
            </div>
          )}
          <div className="bs-command-actions rip-tools">
            <button
              type="button"
              className={titles !== null ? "btn ghost" : sourceStart?.primaryAction ? "btn" : "btn primary"}
              hidden={(exportMode !== "mkv" || titles !== null) && !titlesBusy}
              onClick={() => void probeTitles(false)}
              disabled={readDisabled}
              title={readHint}
            >
              {titlesBusy ? tr("读取中… {0}s", probeElapsedSec) : tr("读取视频列表")}
            </button>
            {choosingVideos && !active && !startBusy && !backupRunningHere && !preview && !previewBusy && (
              <button type="button" className="btn ghost"
                onClick={() => {
                  cancelThumbnailQueue(tr("已停止生成缩略图"));
                  setClosedList(titles);
                  setToolsFor(null);
                  setShowAdvRipOpts(false);
                }}>
                <MediaIcon kind="back" small />{tr("返回")}
              </button>
            )}
            {titles !== null && !titlesBusy && exportMode === "mkv" && (
              <button
                type="button"
                className="btn ghost"
                onClick={() => void probeTitles(true)}
                disabled={
                  !sourceReady ||
                  titlesBusy ||
                  startBusy ||
                  active ||
                  backupRunningHere ||
                  selectedLease !== undefined
                }
                title={tr("忽略缓存重新读盘")}
              >
                <MediaIcon kind="refresh" small />{tr("重新读取")}
              </button>
            )}
            {titlesBusy && (
              <button
                type="button"
                className="btn danger"
                onClick={() => void cancelProbe()}
                disabled={probeCancelBusy}
              >
                {probeCancelBusy ? tr("取消中…") : tr("取消读取")}
              </button>
            )}
            {externalSource === undefined && features.playback && (
              <button
                type="button"
                className="btn"
                onClick={() => void startMenuPlayback()}
                disabled={
                  !sourceReady ||
                  menuPlayBusy ||
                  titlesBusy ||
                  active ||
                  backupRunningHere ||
                  nonPlayLease !== undefined ||
                  sourceKind === "dev"
                }
              >
                {menuPlayBusy ? tr("启动播放…") : tr("▶ 全屏播放菜单")}
              </button>
            )}
            {externalSource === undefined && !features.playback && (
              <span className="capability-note">
                {tr("请在桌面端直接播放光盘；抓取后可用外部播放器无损播放")}
              </span>
            )}
            <button
              type="button"
              className="btn ghost"
              onClick={() => setShowAdvRipOpts((prev) => !prev)}
              aria-expanded={showAdvRipOpts}
            >
              {tr("更多选项")} <MediaIcon kind="more" small />
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={() => {
                void syncJobStatus(jobId);
                void syncBackupStatus(backupJobId);
              }}
              disabled={startBusy || backupStartBusy}
              title={tr("刷新任务状态")}
              hidden={!showAdvRipOpts && !active && !backupRunningHere}
              aria-label={tr("同步抓取与备份任务状态")}
            >
              {tr("同步状态")}
            </button>
          </div>
        </div>

        <div className="bs-command-row rip-output" hidden={!titles && !active && exportMode === "mkv"}>
          <label className="muted" htmlFor="disc-rip-output">{tr("保存位置")}</label>
          <input
            id="disc-rip-output"
            className="bs-text-input bs-output-input"
            type="text"
            value={saveFolder}
            placeholder={
              exportMode === "mkv"
                ? tr("选择保存视频的文件夹")
                : tr("选择文件夹，自动创建备份目录")
            }
            onChange={(event) => exportMode === "backup" ? setBackupDir(event.target.value) : setOutputDir(event.target.value)}
            onBlur={() => { if (exportMode === "mkv") persistOutputDir(outputDir.trim()); }}
            aria-label={tr("保存位置")}
            disabled={active || backupRunningHere || backupStartBusy}
          />
          <button
            type="button"
            className="btn small"
            disabled={active || backupRunningHere || backupStartBusy}
            title={tr("选择文件夹")}
            onClick={() => void browseOutputDir()}
          >
            {tr("选择文件夹")}
          </button>

          {exportMode === "backup" && (
            <label
              className="check-row"
              style={{ alignItems: "center", whiteSpace: "nowrap" }}
              title={tr("备份时解除 AACS 加密")}
            >
              <input
                type="checkbox"
                checked={backupDecrypt}
                onChange={(event) => setBackupDecrypt(event.target.checked)}
                disabled={backupRunningHere || backupStartBusy}
              />
              {tr("备份时解密")}
            </label>
          )}

          <div className="bs-command-actions">
            {exportMode === "mkv" ? (
              <>
                <button
                  type="button"
                  className={ripResult && !active ? "btn" : "btn primary"}
                  onClick={() => void startRip()}
                  disabled={!canStart || backupRunningHere}
                  title={startBlock ?? tr("开始抓取")}
                  aria-describedby={showStartHint ? "bdrip-start-hint" : undefined}
                >
                  {startBusy
                    ? tr("启动中…")
                    : active
                      ? tr("抓取中 {0}%", Math.round(displayPercent))
                      : selectedCount > 0
                        ? tr("保存 {0} 个视频", selectedCount)
                        : tr("保存视频")}
                </button>
                {active && !globalRip && (
                  <button
                    type="button"
                    className="btn danger"
                    onClick={() => void cancelRip()}
                    disabled={cancelBusy}
                  >
                    {cancelBusy ? tr("取消中…") : tr("取消抓取")}
                  </button>
                )}
              </>
            ) : (
              <>
                <button
                  type="button"
                  className="btn primary"
                  onClick={() => void startBackup()}
                  disabled={!canStartBackup}
                  title={backupBlockReason ?? tr("开始备份")}
                >
                  {backupStartBusy
                    ? tr("启动中…")
                    : backupRunningHere
                      ? tr("备份中 {0}%", backupDisplayPercent)
                      : tr("开始备份")}
                </button>
                {backupRunningHere && !globalBackup && (
                  <button
                    type="button"
                    className="btn danger"
                    onClick={() => void cancelBackup()}
                    disabled={backupCancelBusy}
                  >
                    {backupCancelBusy ? tr("取消中…") : tr("取消备份")}
                  </button>
                )}
              </>
            )}
          </div>
        </div>

        {backupSetup && (
          <details className="backup-options">
            <summary>{tr("更多选项")}</summary>
            <label className="check-row">
              <input type="checkbox" checked={failOnHkStall} disabled={backupStartBusy}
                onChange={(event) => setFailOnHkStall(event.target.checked)} />
              {tr("持续两分钟没有进度时停止备份")}
            </label>
          </details>
        )}
        {showAdvRipOpts && !backupSetup && (
          <div className="bs-adv-drawer" role="region" aria-label={tr("抓取策略与 MakeMKV 参数")}>
            <label className="check-row">
              <input
                type="checkbox"
                checked={generateSha256Manifest}
                onChange={(event) => setGenerateSha256Manifest(event.target.checked)}
                disabled={active}
              />
              {tr("MKV 全部成功后生成 SHA256SUMS.txt")}
            </label>
            <label className="check-row">
              <input
                type="checkbox"
                checked={failOnHkStall}
                onChange={(event) => setFailOnHkStall(event.target.checked)}
                disabled={active || backupRunningHere}
              />
              {tr("HK/无输出超过 120s 自动中止")}
            </label>
            <label className="check-row">
              <input
                type="checkbox"
                checked={cleanPartial}
                onChange={(event) => setCleanPartial(event.target.checked)}
                disabled={active}
              />
              {tr("取消或失败时清理未完成的 MKV 文件")}
            </label>
            <label className="check-row">
              {tr("失败标题重试")}
              <select
                className="select"
                value={autoRetryFailedTitles}
                onChange={(event) => setAutoRetryFailedTitles(Number(event.target.value))}
                disabled={active}
              >
                {[0, 1, 2].map((rounds) => (
                  <option key={rounds} value={rounds}>
                    {rounds === 0 ? tr("关闭") : tr("{0} 轮", rounds)}
                  </option>
                ))}
              </select>
              <select
                className="select"
                value={retryCooldownMs}
                onChange={(event) => setRetryCooldownMs(Number(event.target.value))}
                disabled={active || autoRetryFailedTitles === 0}
              >
                {[0, 5000, 10000, 20000, 30000].map((ms) => (
                  <option key={ms} value={ms}>
                    {ms === 0 ? tr("无冷却") : tr("冷却 {0}s", ms / 1000)}
                  </option>
                ))}
              </select>
            </label>
            <button
              type="button"
              className="btn small ghost"
              onClick={() => setShowEngineCards((prev) => !prev)}
            >
              {showEngineCards ? tr("收起 MakeMKV 全局参数 ▴") : tr("MakeMKV 全局参数 ▾")}
            </button>

            {showEngineCards && (
              <div className="bs-inline-hint" role="note" style={{ width: "100%" }}>
                <div>
                  <strong>{tr("MakeMKV 全局参数")}</strong>
                  {tr("请在「高级设置」的「MakeMKV 工具」中修改。")}
                </div>
                {makeMkvDefaultsBusy && <div className="muted">{tr("正在读取当前设置…")}</div>}
                {makeMkvDefaultsError !== null && (
                  <div className="muted">{tr("无法读取设置 · {0}", makeMkvDefaultsError)}</div>
                )}
                {makeMkvDefaults !== null && (
                  <>
                    <ul className="notes" style={{ margin: "4px 0 0" }}>
                      {summarizeMakemkvSettings(makeMkvDefaults.settings).map((item) => (
                        <li key={item}>{item}</li>
                      ))}
                    </ul>
                    {makeMkvDefaults.warning !== null && (
                      <div className="muted">{tr("设置读取警告 · {0}", makeMkvDefaults.warning)}</div>
                    )}
                    {makeMkvDefaults.settingsPath !== "" && (
                      <div className="muted mono">{tr("设置文件 · {0}", makeMkvDefaults.settingsPath)}</div>
                    )}
                  </>
                )}
              </div>
            )}
          </div>
        )}

        {showStartHint && (
          <div id="bdrip-start-hint" className="bs-inline-hint" role="note" aria-live="polite">
            {startBlock}
          </div>
        )}
        {showBackupHint && (
          <div className="bs-inline-hint" role="note">
            {backupBlockReason}
          </div>
        )}

        {/* 疑似残留占用的恢复入口（仅诊断+复制+重试刷新；不新增任何危险操作） */}
        {staleLeases.length > 0 && (
          <div className="hint-line" role="alert" aria-live="polite">
            <strong>{tr("检测到可能残留的光驱占用记录：")}</strong>
            {staleLeases
              .map(
                (lease) =>
                  `${formatDriveBadge(lease.drive)}（${lease.kindLabel}，${lease.staleReason ?? tr("疑似残留占用记录")}）`,
              )
              .join("；")}
            {tr("。请先结束对应的播放或抓取任务，再刷新状态；若仍显示占用，可重启应用或给光驱断电后重试。")}
            <div className="actions" style={{ marginTop: 6 }}>
              <CopyButton text={staleLeaseDiagnostics} label={tr("占用状态诊断")} />
              <button
                type="button"
                className="btn small ghost"
                onClick={() => void refreshLeases()}
                aria-label={tr("刷新占用状态")}
                title={tr("刷新占用状态")}
              >
                {tr("刷新占用状态")}
              </button>
            </div>
          </div>
        )}
      </section>

      {/* 先呈现当前来源可以执行的操作，再显示引导、进度和结果。 */}
      <div className={simpleStart ? "bs-fit-pane bs-pane-scroll media-start-pane" : "bs-fit-pane bs-pane-scroll"}>
        {simpleStart && sourceStart && (
          <MediaStart title={sourceStart.title}
            hint={selectedLease ? readHint : sourceStart.hint}
            more={<>
              {sourceStart.more}
              <button type="button" onClick={() => {
                setToolsFor(scopeKey);
                if (titles) setShowAdvRipOpts(true);
              }}>{tr("更多工具")}</button>
            </>}>
            {sourceStart.primaryAction}
            {sourceReady && !localVideo && (
              <button type="button" className={sourceStart.primaryAction ? "btn" : "btn primary"}
                onClick={() => titles ? setClosedList(null) : void probeTitles(false)}
                disabled={!titles && readDisabled} title={titles ? tr("查看已读取的视频列表") : readHint}>
                <MediaIcon kind="save" />{tr("保存视频")}
              </button>
            )}
            {discSource && (
              <button type="button" className="btn" onClick={() => setExportMode("backup")}><MediaIcon kind="backup" />{tr("备份整盘")}</button>
            )}
          </MediaStart>
        )}
        {showMakemkvGuide && (!simpleStart || titlesError !== null) && (
          <MakeMkvGuideBanner
            entry={makemkvLinks}
            probe={probe}
            probeBusy={probeBusy}
            onRedetect={onRefreshProbe}
            onOpenLink={openVendorLinkForUi}
          />
        )}

        {/*
          D4：由 OpticalHub 托管（externalSource !== undefined）时，LibMMBD 部署提示统一由
          hub 顶部横幅提供（含「一键部署 LibMMBD / 运行环境」），本页不再重复渲染第二条；
          独立挂载（无 hub）时保留本页部署入口，避免失去引导。
        */}
        {externalSource === undefined && libmmbd !== null && libmmbd.state !== "ok" && (
          <div className="bs-notice-strip bs-notice-warn" role="note">
            <div className="bs-notice-text">
              <strong>{tr("加密蓝光 / UHD 蓝光菜单播放与预览提示：")}</strong>
              {libmmbd.detail}{tr("。可在此直接部署 libmmbd。")}
            </div>
            <div className="bs-command-actions">
              {features.depsInstall && (
                <button
                  type="button"
                  className="btn small primary"
                  disabled={libmmbdDeployBusy}
                  onClick={() => void deployLibmmbdInline()}
                >
                  {libmmbdDeployBusy ? tr("部署中…") : tr("部署 libmmbd")}
                </button>
              )}
              {onGoToDeps !== undefined && (
                <button type="button" className="btn small ghost" onClick={onGoToDeps}>
                  {tr("运行环境")}
                </button>
              )}
            </div>
            {!features.depsInstall && (
              <div className="capability-note">{tr("组件安装与部署仅桌面端可用")}</div>
            )}
          </div>
        )}

        {drivesError !== null && (
          <ErrorNote
            title={tr("获取光驱列表失败")}
            message={drivesError}
            onDismiss={() => setDrivesError(null)}
          />
        )}

        {startError !== null && (
          <ErrorNote
            title={tr("抓取启动失败")}
            message={startError}
            hint={describeBdRipError(startError)}
            onDismiss={() => dispatchRipJobs({ type: "clearError", key: scopeKey })}
          />
        )}

        {backupStartError !== null && (
          <ErrorNote
            title={tr("整盘备份启动失败")}
            message={backupStartError}
            hint={describeMakemkvCliError(backupStartError)}
            onDismiss={() => setBackupStartError(null)}
          />
        )}

        {backupEjectNotice !== null && (
          <div className="hint-line" role="alert">
            {backupEjectNotice}
          </div>
        )}

        {/* ─── 实时进度（MKV 抓取 / BDMV 原盘备份） ─── */}
        {active && (
          <section className="card" aria-label={tr("MKV 抓取进度")} aria-live="polite">
            <div className="card-head">
              <h2 className="card-title">{tr("正在抓取 MKV")}</h2>
              <div className="card-head-actions">
                <span className="badge warn">{bdPhaseLabel(displayPhase)}</span>
                <RipTaskTime jobId={jobId} elapsed={globalRip?.rateStats.elapsedSeconds} />
              </div>
            </div>
            <div className="deps-progress-block">
              <div
                className="deps-progress"
                role="progressbar"
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={Math.round(displayPercent)}
              >
                <div
                  className="deps-progress-fill"
                  style={{ width: `${Math.max(0, Math.min(100, displayPercent))}%` }}
                />
              </div>
              <div className="deps-progress-text">
                {tr("整体")} {displayPercent.toFixed(1)}%
                {displayTitlePercent !== null ? tr(" · 当前标题 {0}%", displayTitlePercent.toFixed(1)) : ""}
                {displayTitleId !== null ? tr(" · 标题 #{0}", displayTitleId) : ""}
                {displayTitleIndex !== null && displayTitleCount !== null
                  ? `（${displayTitleIndex + 1}/${displayTitleCount}）`
                  : ""}
                {displayRound > 0
                  ? tr(" · 自动重试第 {0}{1} 轮", displayRound, displayMaxRounds > 0 ? `/${displayMaxRounds}` : "") +
                    (displayErrorKind !== null ? `（${displayErrorKind}）` : "")
                  : ""}
                {displayErrorKind !== null && displayRound === 0 && displayRetryable
                  ? tr(" · {0}（可重试）", displayErrorKind)
                  : ""}
              </div>
              {displayEvent ? <TaskDetails message={displayEvent.message} />
                : <div className="deps-progress-text">{displayMessage}</div>}
              {!globalRip && <RipRateStatsLine stats={ripRate} />}
            </div>
            {displayHkStalled && (
              <div className="hint-line" role="alert">
                {tr("HK 下载停滞，MakeMKV 长时间无响应；可等待恢复或取消后检查网络。")}
              </div>
            )}
          </section>
        )}

        {backupRunningHere && (
          <section className="card" aria-label={tr("BDMV 原盘备份进度")} aria-live="polite">
            <div className="card-head">
              <h2 className="card-title">{tr("正在备份 BDMV 原盘")}</h2>
              <div className="card-head-actions">
                {backupDisplayPhase !== null && (
                  <span className="badge warn">{makemkvBackupPhaseLabel(backupDisplayPhase)}</span>
                )}
                <RipTaskTime jobId={backupJobId} elapsed={globalBackup?.rateStats.elapsedSeconds} />
              </div>
            </div>
            <div className="deps-progress-block">
              <div
                className="deps-progress"
                role="progressbar"
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={backupDisplayPercent}
              >
                <div className="deps-progress-fill" style={{ width: `${backupDisplayPercent}%` }} />
              </div>
              <div className="deps-progress-text">
                {tr("总进度 {0}%", backupDisplayPercent)}
                {!backupDisplayMessage && backupRunning && <span>{tr("等待备份进度更新…")}</span>}
              </div>
              <TaskDetails message={backupDisplayMessage} />
            </div>
          </section>
        )}

        {/* ─── 抓取结果与影片资料 ─── */}
        {terminalEvent !== null && !active && (
          <div className="bs-inline-Banner neutral" role="status">
            <div>
              <span className={`badge ${terminalPhaseBadgeClass(terminalEvent.phase)}`}>
                {bdPhaseLabel(terminalEvent.phase)}
              </span>{" "}
              <TaskDetails message={terminalEvent.message} />
              <RipRateStatsLine stats={ripRate} terminal />
            </div>
          </div>
        )}

        {last !== null &&
          last.error !== null &&
          last.error.code !== "MAKEMKV_PARTIAL" && (
            <ErrorNote
              title={`${
                last.error.code === "MAKEMKV_CANCELLED"
                  ? tr("抓取已取消")
                  : last.result !== null && effectiveResultStatus(last) === "partial"
                    ? tr("抓取未全部完成")
                    : tr("抓取失败")
              }（${last.error.code}）`}
              message={last.error.message}
              hint={last.error.guidance ?? describeBdRipError(last.error.message)}
              onDismiss={() =>
                dispatchRipJobs({ type: "clear", key: scopeKey, now: Date.now() })
              }
            />
          )}

        {last !== null && last.result !== null && (
          <section className="rip-result" aria-label={tr("抓取结果")}>
            <div className="card-head">
              <h2 className="card-title">{tr("视频保存结果")}</h2>
              <div className="card-head-actions">
                <span className={`badge ${bdResultBadgeClass(effectiveResultStatus(last))}`}>
                  {bdResultStatusLabel(effectiveResultStatus(last))}
                </span>
                <span className="card-meta">
                  {tr("{0}/{1} 个标题 · 耗时 {2}",
                    last.result.titlesCompleted,
                    last.result.titlesTotal,
                    formatElapsedMs(last.result.elapsedMs),
                  )}
                </span>
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() =>
                    dispatchRipJobs({ type: "clear", key: scopeKey, now: Date.now() })
                  }
                >
                  {tr("关闭结果")}
                </button>
              </div>
            </div>
            <div className="cd-path-line">
              <span>{tr("输出目录：")}</span>
              <span className="mono">{last.result.outputDir}</span>
              <CopyButton text={last.result.outputDir} label={tr("输出目录")} />
              {canOpenOutputDir && (
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => void openOutputDirSafe(last?.result?.outputDir)}
                  title={tr("打开输出目录")}
                >
                  {tr("打开目录")}
                </button>
              )}
            </div>
            {last.result.manifestPath !== null ? (
              <div className="cd-path-line">
                <span>{tr("SHA256 清单：")}</span>
                <span className="mono">{last.result.manifestPath}</span>
                <CopyButton text={last.result.manifestPath} label={tr("SHA256 清单路径")} />
                <span className="muted">{tr("（{0} 个文件）", last.result.manifestFiles)}</span>
              </div>
            ) : last.result.manifestError !== null ? (
              <div className="hint-line" role="note">
                {tr("SHA-256 清单生成失败 · {0}", last.result.manifestError)}
              </div>
            ) : last.result.manifestSkippedReason !== null ? (
              <div className="muted">{tr("未生成 SHA-256 清单 · {0}", last.result.manifestSkippedReason)}</div>
            ) : null}
            {resultHkNote(last.result.hk) !== null && (
              <div className="muted">{resultHkNote(last.result.hk)}</div>
            )}
            {successWarningNote(effectiveResultStatus(last), last.result.warnings) !== null && (
              <div className="hint-line" role="note">
                {successWarningNote(effectiveResultStatus(last), last.result.warnings)}
              </div>
            )}
            {effectiveResultStatus(last) === "partial" && (
              <div className="hint-line" role="note">
                {last.error?.code === "MAKEMKV_PARTIAL"
                  ? last.error.message
                  : tr("已完成的文件已保留，未完成项见下方列表。")}
                {last.result.pendingTitles.length > 0
                  ? tr(" 未完成的标题：{0}", last.result.pendingTitles.map((id) => `#${id}`).join("、"))
                  : ""}
              </div>
            )}
            {last.result.outputs.length > 0 && (
              <div className="cd-table-wrap">
                <table className="cd-table">
                  <thead>
                    <tr>
                      <th scope="col">{tr("文件")}</th>
                      <th scope="col">{tr("大小")}</th>
                      <th scope="col" className="chapter-ocr-row-cell">{tr("整理视频")}</th>
                      {showExternalPlay && <th scope="col">{tr("外部播放")}</th>}
                    </tr>
                  </thead>
                  <tbody>
                    {last.result.outputs.map((output) => {
                      const mkv = isMkvOutput(output);
                      const open = mkv && chapterOcrOpenPath === output.path;
                      const mounted = mkv && chapterOcrMountedPaths.has(output.path);
                      const splitOpen = mkv && mkvSplitOpenPath === output.path;
                      const splitMounted = mkv && mkvSplitMountedPaths.has(output.path);
                      const status = chapterOcrStatuses[output.path];
                      const splitStatus = mkvSplitStatuses[output.path];
                      const chapterTarget = chapterOcrTargets.get(output.path) ?? null;
                      return (
                        <ChapterDraftScope key={JSON.stringify([last.jobId, output.path])}>
                          <tr>
                            <td className="chapter-output-file">
                              <span className="mono" title={output.path}>
                                {output.fileName}
                              </span>{" "}
                              <CopyButton text={output.path} label={tr("完整路径")} />
                            </td>
                            <td>{formatBytesLabel(output.sizeBytes)}</td>
                            <td className="chapter-ocr-row-cell">
                              {status?.state === "applied" && (
                                <span className="badge ok">
                                  {tr("已写入 {0} 章", status.appliedCount ?? "")}
                                </span>
                              )}{" "}
                              {status?.state === "editing" && (
                                <span className="badge neutral">{tr("编辑中")}</span>
                              )}{" "}
                              {splitStatus?.state === "done" && (
                                <span className="badge ok">
                                  {tr("已拆 {0} 集", splitStatus.outputCount ?? "")}
                                </span>
                              )}{" "}
                              {splitStatus?.state === "splitting" && (
                                <span className="badge warn">{tr("分割中…")}</span>
                              )}{" "}
                              {mkv ? (
                                <>
                                  <button
                                    type="button"
                                    className="btn small ghost chapter-ocr-toggle"
                                    data-chapter-action="toggle-card"
                                    data-mkv-path={output.path}
                                    aria-expanded={open}
                                    aria-controls={`chapter-ocr-panel-${output.path}`}
                                    onClick={() => toggleChapterOcrRow(output.path)}
                                    title={
                                      open
                                        ? tr("收起章节命名")
                                        : chapterTarget !== null
                                          ? tr("给章节或曲目命名，可粘贴歌单或识别菜单（标题 #{0}）", chapterTarget.titleId)
                                          : tr("给章节或曲目命名，可粘贴歌单或识别菜单")
                                    }
                                  >
                                    {open ? tr("收起命名") : tr("章节 / 曲目命名")}
                                  </button>{" "}
                                  <button
                                    type="button"
                                    className="btn small ghost chapter-ocr-toggle"
                                    data-chapter-action="toggle-split"
                                    data-mkv-path={output.path}
                                    aria-expanded={splitOpen}
                                    aria-controls={`mkv-split-panel-${output.path}`}
                                    onClick={() => toggleMkvSplitRow(output.path)}
                                    title={splitOpen ? tr("收起分割") : tr("无损拆分")}
                                  >
                                    {splitOpen ? tr("收起拆分") : tr("无损拆分")}
                                  </button>
                                </>
                              ) : (
                                <span className="muted">{tr("仅 .mkv")}</span>
                              )}
                            </td>
                            {showExternalPlay && (
                              <td>
                                <ExternalPlayActions path={output.path} compact />
                              </td>
                            )}
                          </tr>
                          {mounted && (
                            <tr
                              className="chapter-ocr-row-panel"
                              id={`chapter-ocr-panel-${output.path}`}
                              hidden={!open}
                              aria-hidden={!open}
                            >
                              <td colSpan={showExternalPlay ? 4 : 3}>
                                <ChapterOcrCard
                                  key={last.jobId}
                                  mkvPath={output.path}
                                  mkvFileName={output.fileName}
                                  source={chapterOcrSource.source}
                                  sourceReason={resultChapterSourceReason}
                                  sourceScope={chapterSourceScope}
                                  resultTitle={chapterTarget}
                                  guideMatch={chapterTarget && resultChapterTitles ? guide.choices.get(chapterTarget.titleId) : null}
                                  titles={resultChapterTitles}
                                  selected={selected}
                                  busy={startBusy || active}
                                  playerRunning={playerRunning}
                                  onPlayMenu={sourceReady && resultSourceMatches ? () => void startMenuPlayback() : null}
                                  onRestartMenu={
                                    sourceReady && resultSourceMatches
                                      ? () => void startMenuPlayback({ forceRestart: true })
                                      : null
                                  }
                                  menuPlayBusy={menuPlayBusy}
                                  onNotify={notifyChapterOcr}
                                  onStatusChange={(nextStatus) =>
                                    setChapterRowStatus(output.path, nextStatus)
                                  }
                                  onClose={() => setChapterOcrOpenPath(null)}
                                />
                              </td>
                            </tr>
                          )}
                          {splitMounted && (
                            <tr
                              className="chapter-ocr-row-panel"
                              id={`mkv-split-panel-${output.path}`}
                              hidden={!splitOpen}
                              aria-hidden={!splitOpen}
                            >
                              <td colSpan={showExternalPlay ? 4 : 3}>
                                <MkvSplitCard
                                  mkvPath={output.path}
                                  mkvFileName={output.fileName}
                                  source={chapterOcrSource.source}
                                  sourceReason={resultChapterSourceReason}
                                  sourceScope={chapterSourceScope}
                                  resultTitle={chapterTarget}
                                  guideMatch={chapterTarget && resultChapterTitles ? guide.choices.get(chapterTarget.titleId) : null}
                                  titles={resultChapterTitles}
                                  selected={selected}
                                  busy={startBusy || active}
                                  keywordPrefill={bangumiPrefill}
                                  onNotify={notifyChapterOcr}
                                  onStatusChange={(nextStatus) =>
                                    setMkvSplitRowStatus(output.path, nextStatus)
                                  }
                                  onClose={() => setMkvSplitOpenPath(null)}
                                />
                              </td>
                            </tr>
                          )}
                        </ChapterDraftScope>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
            {exportMode === "mkv" && episodeTargets.length > 0 && (
              <DiscMetadata key={JSON.stringify([chapterSourceScope, last.jobId])} jobId={isWebUi ? last.jobId : undefined}
                keyword={resultSourceMatches ? bangumiPrefill : ""} targets={episodeTargets} disabled={startBusy}
                catalogName={resultSourceMatches ? titles?.guide?.edition?.name : undefined}
                onSplit={(path) => {
                  if (mkvSplitOpenPath !== path) toggleMkvSplitRow(path);
                  const id = "mkv-split-panel-" + path;
                  requestAnimationFrame(() => document.getElementById(id)?.scrollIntoView({ block: "start" }));
                }} />
            )}
            {last.result.removedPartials.length > 0 && (
              <div className="muted">
                {tr("已清理 {0} 个未完成文件。", last.result.removedPartials.length)}
              </div>
            )}
            {last.result.partialOutputs.length > 0 && (
              <div className="hint-line" role="note">
                {tr("未完成文件：")}
                {last.result.partialOutputs.map((path) => (
                  <span key={path}>
                    <span className="mono">{path}</span>{" "}
                    <CopyButton text={path} label={tr("未完成文件路径")} />{" "}
                  </span>
                ))}
              </div>
            )}
            {last.result.titleAttempts.length > 0 && (
              <details
                className="cd-diagnostics"
                open={last.result.titleAttempts.some((attempt) => attempt.status !== "success")}
              >
                <summary>
                  {tr("各标题的尝试记录（{0}{1}）",
                    last.result.titleAttempts.length,
                    last.result.retryRounds > 0 ? tr("；已自动重试 {0} 轮", last.result.retryRounds) : "",
                  )}</summary>
                <ul className="notes">
                  {last.result.titleAttempts.map((attempt, index) => (
                    <li key={`title-attempt-${attempt.titleId ?? "all"}-${index}`}>
                      <span
                        className={`badge ${
                          attempt.status === "success"
                            ? "ok"
                            : attempt.status === "cancelled"
                              ? "neutral"
                              : "error"
                        }`}
                      >
                        {attempt.titleId !== null ? tr("标题 #{0}", attempt.titleId) : tr("全部标题")} ·{" "}
                        {attempt.status === "success"
                          ? tr("成功")
                          : attempt.status === "cancelled"
                            ? tr("已取消")
                            : tr("失败")}
                      </span>{" "}
                      {tr("尝试")} {attempt.attempts} {tr("次")}
                      {attempt.errorKind !== null ? ` · ${attempt.errorKind}` : ""}
                      {attempt.reason !== null ? `：${attempt.reason}` : ""}
                    </li>
                  ))}
                </ul>
              </details>
            )}
            {last.result.warnings.length > 0 && (
              <details className="cd-diagnostics">
                <summary>{tr("警告（{0}）", last.result.warnings.length)}</summary>
                <ul className="notes">
                  {last.result.warnings.map((warning, index) => (
                    <li key={`warning-${index}-${warning}`}>
                      {isTerminatedAfterSaveWarning(warning)
                        ? tr("文件已保存完成，进程提前结束不影响结果：{0}", warning)
                        : warning}
                    </li>
                  ))}
                </ul>
              </details>
            )}

          </section>
        )}

        {/* BDMV 原盘备份结果卡片 */}
        {backupLastFinished !== null && !backupRunningHere && (
          <section className="card" aria-label={tr("原盘备份结果")}>
            <div className="card-head">
              <h2 className="card-title">{tr("BDMV 原盘备份结果")}</h2>
              <div className="card-head-actions">
                <span
                  className={`badge ${makemkvBackupResultBadgeClass(
                    backupLastFinished.result?.status ?? null,
                  )}`}
                >
                  {backupLastFinished.result === null
                    ? backupLastFinished.ok
                      ? tr("完成")
                      : tr("失败")
                    : makemkvBackupResultLabel(backupLastFinished.result.status)}
                </span>
                <span className="card-meta">
                  {backupLastFinished.source} →{" "}
                  <span className="mono">{backupLastFinished.destination}</span>
                  {backupLastFinished.decrypt ? tr(" · 解密") : ""}
                </span>
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => setBackupLastFinished(null)}
                >
                  {tr("关闭")}
                </button>
              </div>
            </div>
            {backupLastFinished.error !== null && (
              <ErrorNote
                title={tr("备份失败：[{0}]", backupLastFinished.error.code)}
                message={backupLastFinished.error.message}
                hint={describeMakemkvBackupErrorCode(backupLastFinished.error.code)}
              />
            )}
            {backupLastFinished.error?.workaroundHosts != null &&
              backupLastFinished.error.workaroundHosts !== "" && (
                <div className="hk-workaround">
                  <div className="check-row" style={{ alignItems: "center" }}>
                    <span>{tr("手动修改 hosts 临时方案（操作后请恢复原文件）：")}</span>
                    <CopyButton
                      text={backupLastFinished.error.workaroundHosts}
                      label="hosts workaround"
                    />
                  </div>
                  <pre className="modal-detail">{backupLastFinished.error.workaroundHosts}</pre>
                </div>
              )}
            {backupLastFinished.result !== null && (
              <>
                <div className="cd-path-line">
                  <span>{tr("备份目录：")}</span>
                  <span className="mono">{backupLastFinished.result.destination}</span>
                  <CopyButton text={backupLastFinished.result.destination} label={tr("备份目录")} />
                  {canOpenOutputDir && (
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() =>
                        void openOutputDirSafe(backupLastFinished.result?.destination)
                      }
                      title={tr("打开备份目录")}
                    >
                      {tr("打开目录")}
                    </button>
                  )}
                  <span className="muted">
                    {tr("（耗时 {0}）", formatElapsedMs(backupLastFinished.result.elapsedMs))}</span>
                </div>
                {backupLastFinished.result.retainedPartials.length > 0 && (
                  <div className="hint-line" role="alert">
                    {tr("已保留 {0} 个未完成项目 · {1}",
                      backupLastFinished.result.retainedPartials.length,
                      backupLastFinished.result.retainedPartials.map((e) => e.path).join("；"),
                    )}
                  </div>
                )}
              </>
            )}
          </section>
        )}

        {/* 探测状态 / 多盘探测切换 / HK 诊断 / 预览横幅 */}
        {titlesBusy && (
          <section className="card" aria-label={tr("视频列表读取进度")} aria-live="polite">
            <div className="card-head">
              <h2 className="card-title">
                {tr("{0}正在读取标题… 已用 {1} 秒",
                  sourceKind === "disc" && drive !== "" ? tr("光驱 {0} ", formatDriveBadge(drive)) : "",
                  probeElapsedSec,
                )}
              </h2>
              <span className="badge warn">{discProbePhaseLabel(probePhase)}</span>
            </div>
            <div className="deps-progress-text" role="status">
              {probeMessage ?? tr("正在开始读取视频列表…")}
            </div>
            {(probePhase === "stallDetected" || probePhase === "retrying") && (
              <div className="hint-line" role="status">
                {tr("MakeMKV 无响应，已自动重试；仍无响应将以「停滞」结束。")}
              </div>
            )}
            {probeListenError !== null && (
              <div className="hint-line" role="note">
                {tr("无法接收读取进度 · {0}", probeListenError)}
              </div>
            )}
          </section>
        )}

        {otherProbes.length > 0 && (
          <div className="bs-inline-Banner neutral" role="status" aria-live="polite">
            <span>{tr("其他正在读取的光驱（{0}）", otherProbes.length)}</span>
            <div className="bs-command-actions">
              {otherProbes.map((entry) => {
                const elapsed =
                  entry.scope.startedAt === null
                    ? 0
                    : Math.max(0, Math.floor((probeClock - entry.scope.startedAt) / 1000));
                const label =
                  entry.drive === null ? entry.key : tr("光驱 {0}", formatDriveBadge(entry.drive));
                return (
                  <span key={entry.key} className="mkv-drive-quick">
                    {entry.drive !== null && externalSource === undefined && (
                      <button
                        type="button"
                        className="btn small primary"
                        onClick={() => selectDrive(entry.drive as string)}
                      >
                        {tr("切到 {0} · {1} · {2} 秒", label, discProbePhaseLabel(entry.scope.phase), elapsed)}</button>
                    )}
                    {entry.drive !== null && externalSource !== undefined && (
                      <span className="badge warn">
                        {label} {discProbePhaseLabel(entry.scope.phase)} · {elapsed}s
                      </span>
                    )}
                    <button
                      type="button"
                      className="btn small danger"
                      onClick={() => void cancelProbe(entry.key)}
                      disabled={probeCancelBusy}
                    >
                      {tr("取消该盘读取")}
                    </button>
                  </span>
                );
              })}
            </div>
          </div>
        )}

        {probeNotice !== null && (
          <div className="hint-line" role="status">
            {probeNotice}
            <button
              type="button"
              className="icon-close"
              style={{ marginLeft: 8 }}
              onClick={() => dispatchProbe({ type: "clearNotice", key: scopeKey })}
              aria-label={tr("关闭提示")}
            >
              ×
            </button>
          </div>
        )}

        {titlesError !== null && (
          <ErrorNote
            title={tr("无法读取视频列表")}
            message={titlesError}
            hint={describeBdRipError(titlesError) ?? tr("请确认已安装 MakeMKV ≥ v2.0.0 且光盘可读。")}
            onDismiss={() => dispatchProbe({ type: "clearError", key: scopeKey })}
          />
        )}

        {listenError !== null && !listenErrorDismissed && (
          <ErrorNote
            title={tr("无法监听抓取进度")}
            message={listenError}
            onDismiss={() => setListenErrorDismissed(true)}
          />
        )}

        {hkModel !== null && (
          <section className="card hk-banner" aria-label={tr("MakeMKV HK 下载异常提示")}>
            <div className="card-head">
              <h2 className="card-title">{hkModel.title}</h2>
              <div className="card-head-actions">
                <span className={`badge ${hkModel.kind === "stalled" ? "error" : "warn"}`}>
                  {hkModel.kind === "stalled"
                    ? tr("停滞")
                    : hkModel.kind === "failed"
                      ? tr("失败/禁用")
                      : tr("下载中")}
                </span>
                <button
                  type="button"
                  className="icon-close"
                  aria-label={tr("关闭提示")}
                  onClick={() => setHkDismissed(true)}
                >
                  ×
                </button>
              </div>
            </div>
            <div className="hk-banner-message">{hkModel.message}</div>
            {hkModel.silentSeconds !== null && (
              <div className="muted">{tr("约 {0} 秒没有响应。", hkModel.silentSeconds)}</div>
            )}
            <TaskDetails message={hkModel.rawMessage} />
            {hkModel.actionable && (
              <>
                <ol className="hk-steps">
                  {HK_MANUAL_STEPS.map((step, index) => (
                    <li key={index}>{tr(step)}</li>
                  ))}
                </ol>
                {hkModel.workaround !== null && (
                  <div className="hk-workaround">
                    <div className="check-row" style={{ alignItems: "center" }}>
                      <span>{tr("手动修改 hosts 临时方案（操作后请恢复原文件）：")}</span>
                      <CopyButton text={hkModel.workaround} label="workaround（hosts）" />
                    </div>
                    <pre className="modal-detail">{hkModel.workaround}</pre>
                  </div>
                )}
              </>
            )}
          </section>
        )}

        {genericStallModel !== null && (
          <section className="card hk-banner" aria-label={tr("MakeMKV 无响应提示")}>
            <div className="card-head">
              <h2 className="card-title">{genericStallModel.title}</h2>
              <div className="card-head-actions">
                <span className="badge warn">{tr("停滞")}</span>
                <button
                  type="button"
                  className="icon-close"
                  aria-label={tr("关闭提示")}
                  onClick={() => setHkDismissed(true)}
                >
                  ×
                </button>
              </div>
            </div>
            <div className="hk-banner-message">{genericStallModel.message}</div>
            <div className="muted">
              {genericStallModel.autoKillNote}{" "}
              {tr("如果反复发生，请检查盘面和光驱，并确认没有其他程序占用光驱。")}
            </div>
          </section>
        )}

        {preview !== null && (
          <div className="bs-inline-Banner warn" role="status" aria-live="polite">
            <div>
              <strong>{tr("正在预览标题 #{0}", preview.titleId)}</strong> ·{" "}
              <span className="mono">{preview.url}</span>（
              {preview.occupiedDrive !== null
                ? tr("临时占用光驱 {0}，关闭窗口或停止后自动释放", formatDriveBadge(preview.occupiedDrive))
                : tr("不占用物理光驱")}
              ）
            </div>
            <button
              type="button"
              className="btn small danger"
              onClick={() => void stopPreview({ toastStop: true })}
              disabled={previewBusy !== null}
            >
              {previewBusy?.kind === "stopping" ? tr("停止中…") : tr("■ 停止预览")}
            </button>
          </div>
        )}

        {previewNotice !== null && (
          <div className="hint-line" role="status">
            {previewNotice}
            <button
              type="button"
              className="icon-close"
              style={{ marginLeft: 8 }}
              onClick={() => setPreviewNotice(null)}
              aria-label={tr("关闭预览提示")}
            >
              ×
            </button>
          </div>
        )}

        {previewError !== null && (
          <ErrorNote
            title={tr("标题预览失败")}
            message={previewError}
            hint={describeTitlePreviewError(previewError)}
            onDismiss={() => setPreviewError(null)}
          />
        )}

        {/* ─── 主工作体：按当前导出模式展示「标题列表（预览+勾选）」或「原盘备份概览」 ─── */}
        {simpleStart || backupSetup || backupRunningHere ? null : exportMode === "backup" ? (
          <div className="bs-empty-hero rip-empty">
            <div className="bs-empty-title">
              {tr("原盘备份 · {0}", drive !== "" ? formatDriveBadge(drive) : tr("未选择"))}
            </div>
            <div className="muted">{tr("指定输出目录后，选择「开始备份」保存完整目录结构。")}</div>
          </div>
        ) : titles === null && !titlesBusy && !idleSource ? (
          <div className="bs-empty-hero rip-empty">
            <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor"
              strokeWidth="1.45" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M4 5h16M4 10h16M4 15h7M4 20h7M16 14l5 3.5-5 3.5Z" />
            </svg>
            <div className="bs-empty-title">
              {sourceReady ? tr("尚未读取标题") : tr("选择本地媒体")}
            </div>
            <div>{sourceReady ? tr("点击「读取视频列表」后，可预览并选择要保存的视频。")
              : sourceKind === "dev" ? tr("请填写设备路径，或选择上方的光驱。") : tr("打开 ISO 镜像或原盘目录，即可读取视频标题。")}</div>
          </div>
        ) : titles !== null ? (
          <section ref={thumbListRef} className="bs-table-section" aria-label={tr("标题列表")}>
            <div className="bs-disc-summary-bar">
              <div className="bs-disc-summary-tags">
                <strong title={identity.detail || undefined}>{identity.name || titles.disc.name || tr("未命名盘片")}</strong>
                {identity.disc && <span className="muted">{identity.disc}</span>}
                {guide.summary && <span className="muted">{guide.summary}</span>}
                <span className="muted">{tr("已选 {0}/{1}", selectedCount, titles.titles.length)}</span>
                {titles.cached && <span className="muted">{tr("上次读取的列表")}</span>}
                {!boundToSource && <span className="badge error">{tr("来源不匹配，请重新读取")}</span>}
                {/* 探测补充状态：进程未确认退出 / 输出已尽量回收（缺省字段显示「未知」，不伪造） */}
                {probeRetryInfo?.killUnconfirmed === true && (
                  <span
                    className="badge error"
                    title={tr("上次进程未确认退出，详见下方诊断")}
                  >
                    {tr("上次进程未确认退出")}
                  </span>
                )}
                {probeRetryInfo?.salvaged === true && (
                  <span
                    className="badge warn"
                    title={tr("输出已完整，进程退出受阻，已保留读取结果")}
                  >
                    {tr("输出已尽量回收")}
                  </span>
                )}
              </div>

              {titles.titles.length > 0 && (
                <div className="bs-disc-summary-tools">
                  <div className="video-batch-actions" role="group" aria-label={tr("批量选择视频")}>
                    {titles.guide && titles.guide.recommendedIds.length > 0 &&
                      (titles.guide.edition || guide.groups.length > 0) && (
                      <button type="button" className="btn small ghost" disabled={active || !boundToSource}
                        onClick={() => selectGuide(titles.guide!.recommendedIds)}>
                        {tr("使用推荐")}
                      </button>
                    )}
                    {guide.groups.length === 1 && (
                      <button type="button" className="btn small ghost" disabled={active || !boundToSource}
                        onClick={() => selectGuide([guide.groups[0].compilation])}>{tr("只选连播版")}</button>
                    )}
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={toggleAllTitles}
                      disabled={active}
                    >
                      {selectedCount === titles.titles.length ? tr("全不选") : tr("全选")}
                    </button>
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={selectMainTitleOnly}
                      disabled={active || longestDurationTitle === null}
                      title={
                        longestDurationTitle === null
                          ? tr("没有时长已知且未标记为疑似假轨的视频")
                          : tr("跳过疑似假轨，选择最长的视频 #{0} · {1} · {2}", longestDurationTitle.id, titleNameLabel(
                              longestDurationTitle,
                            ), longestDurationTitle.durationLabel)
                      }
                    >
                      {tr("只选最长视频")}
                    </button>
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={selectFeatureTitles}
                      disabled={active || featureLengthTitleIds.length === 0}
                      title={
                        featureLengthTitleIds.length === 0
                          ? tr("没有符合条件且未标记为疑似假轨的视频")
                          : tr("勾选至少 10 分钟的视频，跳过疑似假轨（共 {0} 个）", featureLengthTitleIds.length)
                      }
                    >
                      {tr("选中 10 分钟以上")}
                    </button>
                  </div>
                  <label hidden={!showAdvRipOpts && !allMode} className="check-row" style={{ alignItems: "center" }}>
                    <input
                      type="checkbox"
                      checked={allMode}
                      onChange={(event) => setAllFor(event.target.checked ? titles : null)}
                      disabled={active}
                    />
                    {tr("保存整盘所有视频")}
                  </label>
                  {canThumbnail && (
                    <label className="check-row">
                      <input
                        type="checkbox"
                        checked={thumbsEnabled}
                        onChange={(event) => setThumbsEnabled(event.target.checked)}
                      />
                      {tr("缩略图")}
                    </label>
                  )}
                  {thumbBase && quickThumbs.length > 0 && !thumbRunning && (
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() => void runThumbnailBatch(quickThumbs, tr("正在生成预览图"), thumbBase)}
                      disabled={thumbBlocked}
                      title={tr("优先已选视频，本次生成 {0} 张。{1}{2}", quickThumbs.length, sourceKind === "disc" || sourceKind === "dev" ? tr("抽帧期间占用光驱。") : "", thumbnailEstimateText(quickThumbs.length, 1))}
                    >
                      <MediaIcon kind="image" small />{tr("生成预览图")}
                    </button>
                  )}
                  {showAdvRipOpts && thumbBase && allThumbs.length > quickThumbs.length && !thumbRunning && (
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() => void runThumbnailBatch(allThumbs, tr("正在补齐预览图"), thumbBase)}
                      disabled={thumbBlocked}
                      title={thumbnailEstimateText(allThumbs.length, 1)}
                    >
                      {allThumbs.length < thumbRanked.length - thumbReadyIds.size
                        ? tr("再生成 {0} 张", allThumbs.length) : tr("生成全部缩略图")}
                    </button>
                  )}
                  {(thumbQueue.state === "running" || thumbQueue.state === "paused") && (
                    <>
                      <span className="muted" role="status" aria-live="polite">
                        {thumbQueue.done}/{thumbQueue.total}
                        {thumbQueue.state === "paused" ? tr(" 暂停") : tr(" 抽帧中")}
                      </span>
                      <button
                        type="button"
                        className="btn small danger"
                        onClick={() => cancelThumbnailQueue(tr("用户取消缩略图"))}
                      >
                        {tr("取消抽帧")}
                      </button>
                    </>
                  )}
                  {((thumbQueue.state === "done" && showAdvRipOpts) ||
                    thumbQueue.state === "cancelled" ||
                    thumbQueue.state === "error") &&
                    thumbQueue.message !== null && (
                      <span
                        className={`toolbar-status ${
                          thumbQueue.state === "error" ? "thumb-queue-error" : ""
                        }`}
                      >
                        {thumbQueue.message}
                      </span>
                    )}
                  {thumbsEnabled && thumbnailListenError !== null && (
                    <span className="toolbar-status thumb-queue-error">
                      {thumbnailListenError}
                    </span>
                  )}
                </div>
              )}
            </div>

            {/* 异常探测的恢复说明 + 诊断详情（不自动重试/不伪造状态；技术字段只在折叠/复制文本里） */}
            {probeRetryInfo !== null && probeRetryInfo.attention && (
              <div className="hint-line" role="note" aria-live="polite">
                <strong>{tr("读取过程异常：")}</strong>
                {probeRetryInfo.guidance !== null && (
                  <ul className="notes">
                    {probeRetryInfo.guidance.split("\n").map((line, index) => (
                      <li key={`probe-retry-guidance-${index}`}>{line}</li>
                    ))}
                  </ul>
                )}
                <details className="cd-diagnostics" style={{ marginTop: 6 }}>
                  <summary>{tr("诊断详情（可复制反馈）")}</summary>
                  <p className="muted">{probeRetryInfo.summary}</p>
                  <div className="actions" style={{ marginTop: 6 }}>
                    <CopyButton text={probeRetryInfo.copyText} label={tr("读取诊断")} />
                  </div>
                </details>
              </div>
            )}

            {thumbBase && !thumbRunning && quickThumbs.length > 0 &&
              (thumbQueue.state === "idle" && thumbQueue.message ? (
                <div className="muted">{thumbQueue.message}</div>
              ) : thumbBase.uhd ? (
                <div className="muted">{tr("UHD 首张预览图可能需要几十秒，生成时可随时取消。")}</div>
              ) : sourceKind === "disc" || sourceKind === "dev" ? (
                <div className="muted">{tr("生成预览时会占用光驱。{0}", thumbBase.cacheKey ? tr("已有画面会自动显示。") : tr("缺少盘片 ID，预览图仅在当前列表显示。"))}</div>
              ) : null)}

            {titles.similarLongTitles !== undefined && (
              <p className="hint-line" role="note">
                {tr("有 {0} 个视频时长接近，可能是分集或同一影片的不同播放列表。请预览后选择。", titles.similarLongTitles)}
              </p>
            )}

            {boundToSource && !active && !ripResult && selectedCount > 0 && titles.guide?.layoutKey.startsWith("v1:") && (
              <ExistingCaptureHint query={{ kind: "mkv", layoutKey: titles.guide.layoutKey,
                titleIds: (allMode ? titles.titles.map((t) => t.id) : [...selected]).sort((a, b) => a - b) }} />
            )}
            {titles.titles.length === 0 ? (
              <div className="empty-state">
                {tr("未发现可用视频标题。")}
              </div>
            ) : (
              <div className="cd-table-wrap">
                <table className="cd-table video-list">
                  <thead>
                    <tr>
                      <th scope="col">{tr("选择")}</th>
                      {features.playback && (
                        <th scope="col" className="title-preview-cell">
                          {tr("预览")}
                        </th>
                      )}
                      {thumbsEnabled && <th scope="col">{tr("画面")}</th>}
                      <th scope="col">{tr("视频")}</th>
                      <th scope="col">{tr("时长")}</th>
                      <th scope="col">{tr("大小")}</th>
                      <th scope="col">{tr("详情")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {titles.titles.map((title) => {
                      const checked = allMode || selected.has(title.id);
                      const previewing = preview !== null && preview.titleId === title.id;
                      const otherPreviewing = preview !== null && preview.titleId !== title.id;
                      const planResult = titlePreviewPlan({
                        sourceKind,
                        drive,
                        sourceValue,
                        mediaKind: titles.disc.mediaKind,
                        sourceMpls: title.sourceMpls,
                        titleId: title.id,
                      });
                      const previewBlock: string | null = previewing
                        ? null
                        : otherPreviewing
                          ? tr("正在预览标题 #{0}，请先停止当前预览。", preview.titleId)
                          : previewBlockedReason ?? (planResult.ok ? null : planResult.reason);
                      const previewTitle =
                        previewBlock ??
                        (planResult.ok
                          ? tr("mpv 窗口预览 {0}{1}", planResult.plan.label, planResult.plan.occupiedDrive !== null
                                ? tr("（临时占用光驱 {0}）", formatDriveBadge(planResult.plan.occupiedDrive))
                                : "")
                          : undefined);
                      const capable = thumbBase !== null && isThumbnailCapableTitle(title, titles.disc.mediaKind);
                      return (
                        <Fragment key={title.id}>
                          <tr>
                            <td>
                              <input
                                type="checkbox"
                                checked={checked}
                                disabled={allMode || active}
                                onChange={() => toggleTitle(title.id)}
                                title={describeTitleForSelection(title)}
                                aria-label={tr("选择标题 {0}", title.id)}
                              />
                            </td>
                            {features.playback && (
                              <td className="title-preview-cell" title={previewBlock ?? undefined}>
                                {previewing ? (
                                  <button
                                    type="button"
                                    className="btn small danger"
                                    onClick={() => void stopPreview({ toastStop: true })}
                                    disabled={previewBusy !== null}
                                  >
                                    {previewBusy?.kind === "stopping" ? tr("停止中…") : tr("■ 停止")}
                                  </button>
                                ) : (
                                  <button
                                    type="button"
                                    className="btn small ghost"
                                    onClick={() => void startPreview(title)}
                                    disabled={previewBlock !== null || previewBusy !== null}
                                    title={previewTitle}
                                  >
                                    {previewBusy?.kind === "starting" &&
                                    previewBusy.titleId === title.id
                                      ? tr("启动中…")
                                      : <><svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
                                          <path fill="currentColor" d="M2 1.8a.8.8 0 0 1 1.2-.7l7.1 4.2a.8.8 0 0 1 0 1.4l-7.1 4.2a.8.8 0 0 1-1.2-.7Z" />
                                        </svg>{tr("预览")}</>}
                                  </button>
                                )}
                              </td>
                            )}
                            {thumbsEnabled && <td className="thumb-cell">
                              <TitleThumbnailCell
                                title={title}
                                state={thumbFrames[title.id]}
                                enabled={thumbsEnabled}
                                capable={capable}
                                similarity={thumbFrames[title.id]?.similarity ?? null}
                                frameCount={thumbFrames[title.id]?.frames?.length ?? 0}
                                onOpen={() => openThumbnailModal(title)}
                              />
                            </td>}
                            <td className="video-name">
                              {guide.names.get(title.id)
                                ? <span title={titleNameLabel(title)}>{guide.names.get(title.id)}</span>
                                : titleNameLabel(title)}
                              {previewing && (
                                <span className="badge warn" style={{ marginLeft: 6 }}>
                                  {tr("预览中")}
                                </span>
                              )}
                              {title.suspectedFake && (
                                <span
                                  className="badge error"
                                  style={{ marginLeft: 6 }}
                                  title={title.fakeReasons.join("\n")}
                                >
                                  {fakeBadgeLabel(title)}
                                </span>
                              )}
                            </td>
                            <td>{title.durationLabel}</td>
                            <td>{titleSizeLabel(title)}</td>
                            <td>
                              <button type="button" className="btn small ghost" aria-expanded={expandedTitle === title}
                                onClick={() => setExpandedTitle(expandedTitle === title ? null : title)}>
                                {expandedTitle === title ? tr("收起") : tr("详情")} <MediaIcon kind="more" small />
                              </button>
                            </td>
                          </tr>
                          {expandedTitle === title && (
                            <tr className="video-details">
                              <td colSpan={5 + Number(features.playback) + Number(thumbsEnabled)}>
                                <ul className="notes">
                                  <li>{tr("编号 {0} · 章节 {1} · {2}", title.id, title.chapters ?? tr("未知"), titleMplsLabel(title))}</li>
                                  <li>{titleStreamsLabel(title)}</li>
                                  <li>{tr("输出文件名 · {0}", title.outputName ?? tr("未知"))}</li>
                                  <li>{tr("片段顺序 · {0}", title.segmentMap ?? tr("未知"))}</li>
                                  <li>
                                    {tr("视频 · {0}{1}", title.videoResolution ?? tr("未知"), title.videoCodec !== null ? ` · ${title.videoCodec}` : "")}
                                  </li>
                                  {title.suspectedFake && (
                                    <li>
                                      <strong>{tr("疑似假轨道：")}</strong>
                                      {title.fakeReasons.join("；")}
                                    </li>
                                  )}
                                  {title.fakeReports.map((report, index) => (
                                    <li key={`${title.id}-fake-${index}`}>
                                      {report.kind}：{report.message}
                                    </li>
                                  ))}
                                </ul>
                              </td>
                            </tr>
                          )}
                        </Fragment>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}

            <details className="cd-diagnostics">
              <summary>{tr("光盘信息与诊断")}</summary>
              <div className="bs-disc-summary-tags">
                <span className="badge neutral">
                  {titles.disc.discType ?? tr("未知")} · {bdMediaKindLabel(titles.disc.mediaKind)}
                </span>
                {titles.drive !== null && (
                  <span
                    className={`badge ${
                      sourceKind !== "disc" || titles.drive === drive ? "ok" : "error"
                    }`}
                  >
                    {tr("来自 {0}{1}", formatDriveBadge(titles.drive), sourceKind === "disc" && titles.drive !== drive ? tr("（不一致）") : "")}
                  </span>
                )}
                {titles.drive === null && sourceKind !== "disc" && (
                  <span className={`badge ${boundToSource ? "ok" : "error"}`}>
                    {tr("来自 {0}", titles.source)}
                  </span>
                )}
                {titles.disc.discId !== null && (
                  <span className="mono muted">ID: {titles.disc.discId}</span>
                )}
                {titles.disc.driveName !== null && (
                  <span className="muted">{titles.disc.driveName}</span>
                )}
                <span className="muted">
                  {probedAt !== null ? formatTime(probedAt) : "—"} · {titles.elapsedMs}ms
                  {titles.cached ? tr("（缓存）") : ""}
                </span>
                {titles.discIndex !== null && (
                  <span className="muted">{tr("光驱 #{0}", titles.discIndex)}</span>
                )}
                {titles.disc.titlesCount !== null && <span>{tr("盘上声明的标题数 · {0}", titles.disc.titlesCount)}</span>}
              </div>
              <ul className="notes">
                {titles.diagnostics.map((line, index) => (
                  <li key={`diagnostic-${index}-${line}`}>{line}</li>
                ))}
                {titles.fakeDiagnostics.map((report, index) => (
                  <li key={`fake-${index}`}>
                    {tr("疑似假轨 · 标题 {0} · {1}{2}{3}",
                      report.titleId ?? tr("未归属"),
                      report.message,
                      report.declaredLength !== null &&
                      tr("（声明 {0} / 实际 {1}）", report.declaredLength, report.realLength ?? tr("未知")),
                      report.fakeCellsPercent !== null && tr("（假 cell {0}%）", report.fakeCellsPercent),
                    )}
                  </li>
                ))}
                {titles.messages.map((message, index) => (
                  <li key={`msg-${index}`}>
                    MSG:{message.code}（{message.severity}）{message.text}
                  </li>
                ))}
                <li>
                  {tr("解析 {0} 行，未识别 {1} 行{2}",
                    titles.parser.parsedLines,
                    titles.parser.unknownLines,
                    titles.parser.lastUnknown !== null
                    ? tr("（最后未知行：{0}）", titles.parser.lastUnknown)
                    : "",
                  )}
                </li>
              </ul>
            </details>
          </section>
        ) : null}

        <div hidden={hideExtraTools} className="rip-extra-tools">
          {/*
            Wave E2：把「无损拆分」与「菜单 OCR 章节命名」合并为一个安静的后期工具抽屉。
            默认收起；首次展开 / 首次切到某标签页才挂载对应卡片，未使用时零挂载开销。
          */}
          {!chapterOcrSource.supported && (sourceKind === "dev" || (sourceKind === "disc" && drive !== "")) && (
            <p className="hint-line" role="note">{chapterOcrSource.reason}</p>
          )}
          {chapterOcrSource.supported && (
            <details
              className="cd-diagnostics"
              open={standaloneToolsOpen}
              onToggle={(event) => {
                const nextOpen = event.currentTarget.open;
                setStandaloneToolsOpen(nextOpen);
                if (!nextOpen) return;
                if (standaloneToolsTab === "split") setStandaloneSplitMounted(true);
                else setStandaloneChapterMounted(true);
              }}
            >
              <summary>{tr("已有 MKV 处理工具")}</summary>
              <div style={{ marginTop: 10 }}>
                <div
                  className="bs-export-mode-switch"
                  role="tablist"
                  aria-label={tr("已有 MKV 处理工具")}
                  style={{ flexWrap: "wrap", maxWidth: "100%" }}
                >
                  <button
                    type="button"
                    role="tab"
                    aria-selected={standaloneToolsTab === "split"}
                    className={`bs-export-seg ${standaloneToolsTab === "split" ? "is-active" : ""}`}
                    onClick={() => {
                      setStandaloneToolsTab("split");
                      setStandaloneSplitMounted(true);
                    }}
                  >
                    {tr("无损拆分")}
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={standaloneToolsTab === "chapter"}
                    className={`bs-export-seg ${standaloneToolsTab === "chapter" ? "is-active" : ""}`}
                    onClick={() => {
                      setStandaloneToolsTab("chapter");
                      setStandaloneChapterMounted(true);
                    }}
                  >
                    {tr("章节 / 曲目命名")}
                  </button>
                </div>

                <ChapterDraftScope>
                  {standaloneSplitMounted && (
                    <div hidden={standaloneToolsTab !== "split"} style={{ marginTop: 10 }}>
                      <MkvSplitCard
                        allowPickSourceMkv
                        keywordPrefill={bangumiPrefill}
                        mkvPath={standaloneMkv}
                        onPickMkv={setStandaloneMkv}
                        mkvFileName={standaloneMkv.split(/[\\/]/u).pop() ?? ""}
                        sourceScope={chapterSourceScope}
                        source={chapterOcrSource.source}
                        sourceReason={null}
                        titles={titles?.titles ?? null}
                        selected={selected}
                        busy={startBusy || active}
                        onNotify={notifyChapterOcr}
                      />
                    </div>
                  )}

                  {standaloneToolsTab === "chapter" && (
                    <p
                      className="muted"
                      style={{ margin: "10px 0 0", fontSize: 11.5, lineHeight: 1.55 }}
                    >
                      {tr("选择与光盘或镜像对应的 MKV。可手填、粘贴或识别菜单，校对的名称也可用于逐章拆分。")}
                    </p>
                  )}

                  {standaloneChapterMounted && (
                    <div hidden={standaloneToolsTab !== "chapter"} style={{ marginTop: 10 }}>
                      <ChapterOcrCard
                        allowPickTargetMkv
                        mkvPath={standaloneMkv}
                        onPickMkv={setStandaloneMkv}
                        mkvFileName={standaloneMkv.split(/[\\/]/u).pop() ?? ""}
                        source={chapterOcrSource.source}
                        sourceReason={null}
                        sourceScope={chapterSourceScope}
                        titles={currentChapterTitles}
                        selected={selected}
                        busy={startBusy || active}
                        playerRunning={playerRunning}
                        onPlayMenu={sourceReady ? () => void startMenuPlayback() : null}
                        onRestartMenu={
                          sourceReady
                            ? () => void startMenuPlayback({ forceRestart: true })
                            : null
                        }
                        menuPlayBusy={menuPlayBusy}
                        onNotify={notifyChapterOcr}
                        onClose={() => setStandaloneToolsOpen(false)}
                      />
                    </div>
                  )}
                </ChapterDraftScope>
              </div>
            </details>
          )}

        </div>
      </div>

      {/* R110：缩略图放大/重新抽帧弹窗 */}
      {thumbModal !== null && (
        <TitleThumbnailModal
          modal={{
            ...thumbModal,
            dataUrl: modalFrame?.dataUrl ?? null,
            position: modalFrame?.position ?? null,
            frames: modalFrame?.frames ?? [],
            similarity: modalFrame?.similarity ?? null,
            error: modalFrame?.error ?? null,
            loading: thumbQueue.state === "running" || thumbQueue.state === "paused",
          }}
          title={
            titles === null
              ? null
              : titles.titles.find((title) => title.id === thumbModal.titleId) ?? null
          }
          mediaKind={titles?.disc.mediaKind ?? null}
          blocked={thumbBlocked || !thumbBase}
          optical={sourceKind === "disc" || sourceKind === "dev"}
          onCancel={() => cancelThumbnailQueue(tr("已停止生成预览图"))}
          onClose={() => setThumbModal(null)}
          onPresetChange={(preset) =>
            setThumbModal((prev) => (prev === null ? prev : { ...prev, preset }))
          }
          onRerun={rerunThumbnailModal}
          onDismissError={() =>
            setThumbFrames((prev) => ({
              ...prev,
              [thumbModal.titleId]: { ...prev[thumbModal.titleId], error: undefined },
            }))
          }
        />
      )}

      {/* R56：同盘播放占用冲突弹窗（「先停止播放并继续」） */}
      {driveConflict !== null && (
        <div className="modal-backdrop" role="presentation">
          <div
            ref={driveConflictDialogRef}
            className="modal-card"
            role="dialog"
            aria-modal="true"
            aria-labelledby="bdrip-drive-conflict-title"
            aria-describedby="bdrip-drive-conflict-desc"
            tabIndex={-1}
          >
            <h2 id="bdrip-drive-conflict-title" className="modal-title">
              {tr("光驱正在播放中")}
            </h2>
            <p id="bdrip-drive-conflict-desc" className="modal-text">
              {tr("光驱")} <strong>{formatDriveBadge(driveConflict.drive)}</strong> {tr("正在播放，无法同时执行")}
              {driveConflict.mode === "backup" ? tr("整盘备份") : tr("抓取")}{tr("。是否先停止播放并继续？")}
            </p>
            <pre className="modal-detail">{driveConflict.message}</pre>
            <div className="actions">
              <button
                type="button"
                className="btn primary"
                onClick={() => void confirmStopPlaybackAndRetry()}
                disabled={stopPlaybackBusy}
              >
                {stopPlaybackBusy ? tr("正在停止播放…") : tr("先停止播放并继续")}
              </button>
              <button
                type="button"
                className="btn ghost"
                onClick={() => setDriveConflict(null)}
                disabled={stopPlaybackBusy}
              >
                {tr("取消")}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
