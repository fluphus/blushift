import { tr } from "../i18n/text.ts";
import { isStagedCapture } from "../lib/captureHistory";
import { ExistingCaptureHint } from "./ExistingCaptureHint";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { SearchBar } from "./SearchBar";
import { isAbsoluteMediaPath } from "../lib/mediaPaths";
import { MediaIcon, MediaStart } from "./MediaStart";
import { useCdProgress } from "../hooks/useCdProgress";
import { useRipRate } from "../hooks/useRipRate";
import {
  canStartCdRipJob,
  EMPTY_CD_RIP_JOBS,
  getCdRipJob,
  isCdRipJobRunning,
  isCdRipTerminalPhase,
} from "../lib/parallelRipJobs";
import { cdRipSnapshotReducer, subscribeWebUiTaskSnapshot } from "../lib/webUiTaskSnapshot";
import type { CdRipSnapshotAction } from "../lib/webUiTaskSnapshot";
import { CD_AUDIO_FRAME_BYTES, parseRipStartedAtMs } from "../lib/ripRate";
import {
  MANUAL_OFFSET_MAX,
  MANUAL_OFFSET_MIN,
  arVerificationPresentation,
  cdArchiveVerificationSummary,
  cdErrorCode,
  cdTrackCopyPresentation,
  ctdbRepairBadgeClass,
  ctdbRepairDetailText,
  ctdbRepairEncodingSourceLabel,
  ctdbRepairOutcomeKind,
  ctdbRepairStatusLabel,
  ctdbVerificationPresentation,
  describeCdError,
  formatDiscIdHex,
  framesToDuration,
  framesToMsf,
  htoaLabel,
  mapMetadataTrackTitles,
  mergeMetadataSelection,
  metadataSourceBadgeClass,
  metadataSourceLabel,
  normalizeUpcEan,
  offsetSourceLabel,
  offsetVerificationText,
  parseManualOffset,
  tocSummary,
  toolStatusSummary,
  trackKindLabel,
} from "../lib/cd";
import { copyText } from "../lib/clipboard";
import { formatBytes, formatDriveBadge, formatTime } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import CdAutoCalibrationCard from "./CdAutoCalibrationCard";
import {
  archiveRecord,
  cdJobStatus,
  cdListDrives,
  cdLookupMetadata,
  cdLookupMetadataCandidate,
  cdLookupMetadataPlatformUrl,
  cdLookupMetadataRelease,
  cdMetadataSettingsGet,
  cdProbeToc,
  cdRipCancel,
  cdRipStart,
  cdSearchMetadata,
  cdToolStatus,
  describeDriveLeaseError,
  dialogPickFolder,
  notifyArchiveChanged,
  openOutputDir,
  playerStatus,
  playerStop,
  toErrorMessage,
} from "../lib/ipc";
import type {
  ArchiveRecordInput,
  CdDriveDto,
  CdMetadataCandidateDto,
  CdMetadataDto,
  CdMetadataReleaseDto,
  CdMetadataSearchDto,
  CdMetadataSearchEntity,
  CdMetadataSettingsDto,
  CdMetadataSourceDto,
  CdMetadataSourceLogDto,
  CdProgressEventDto,
  CdProbeDto,
  CdRipMetadataDto,
  CdRipTrackMetadataDto,
  CdRipLyricsDto,
  CdTocDto,
  CdToolStatusDto,
} from "../lib/types";
import { cdProbeCache, clearCdProbeCache } from "../lib/pageProbeCache";
import {
  getSelectedDrive,
  setSelectedDrive,
  subscribeSelectedDrive,
  useSelectedDrive,
} from "../lib/selectedDrive";
import { CdLyricsPanel, type CdLyricsAudioTrack } from "./CdLyricsPanel";
import { CdMetadataCandidates, CdMetadataSettingsCard } from "./CdMetadataSources";
import { BangumiScrapeCard } from "./BangumiScrapeCard";
import type { BangumiApplyResult } from "./BangumiScrapeCard";
import { useDiscEventsContext } from "./DiscEventsProvider";
import { ErrorNote } from "./ErrorNote";
import {
  ExternalPlayActions,
  isExternalPlayablePath,
} from "./ExternalPlayActions";
import { useOptionalGlobalTaskMonitor, useSharedDriveLeases } from "./GlobalTaskMonitor";
import { CdRipProgress } from "./CdRipProgress";
import { useToast } from "./Toast";

export interface CdPanelProps {
  /** 跳转到依赖页（工具缺失/依赖引导）。 */
  onGoToDeps?: () => void;
  /** 由顶层「光盘」中枢按物理光驱绑定独立实例（多光驱并发时各盘独立保留 TOC/校准/歌词/元数据）。 */
  fixedDrive?: string;
  /** 中枢会把枚举发现的换驱、退盘与系统事件归并为同一个盘片代次。 */
  mediaRevision?: number;
  selfTestBusy?: boolean;
}

interface CdDiscScope {
  drive: string;
  probeGeneration: number;
}

const OUTPUT_DIR_STORAGE_KEY = "blushift.cd.outputDir";
/**
 * 与后端 `commands::CD_PROBE_STAGE_CYANRIP` 一致：该 stage 只由 `cd_probe_toc`
 * 的整盘读取边界预检产生，语义是 stock cyanrip 无法按当前 TOC 读取末音频轨、
 * 正式抓取会在启动前被拒绝。它不是可折叠的普通非致命诊断。
 */
const CD_PROBE_STAGE_CYANRIP = "cyanrip";
/**
 * R104：CTDB 云端纠错风险确认（持久化一次性）。
 *
 * 未确认 → 首次开始抓轨时弹风险确认；确认后写 localStorage，之后不再每次弹窗；
 * 用户可随时「重置风险确认」使下次重新弹窗。localStorage 不可用时退化为本次
 * 会话内存确认（仍会弹窗，不会放宽门禁）。
 */
const CTDB_REPAIR_ACK_STORAGE_KEY = "blushift.ctdbRepairAcknowledged";
const CTDB_REPAIR_ACK_VALUE = "1";

/** 读取 CTDB repair 持久风险确认（异常/不可用视为未确认）。 */
function readCtdbRepairAcknowledged(): boolean {
  try {
    return window.localStorage.getItem(CTDB_REPAIR_ACK_STORAGE_KEY) === CTDB_REPAIR_ACK_VALUE;
  } catch {
    return false;
  }
}

/** 写入/清除 CTDB repair 持久风险确认（失败不影响抓轨）。 */
function writeCtdbRepairAcknowledged(acknowledged: boolean): void {
  try {
    if (acknowledged) {
      window.localStorage.setItem(CTDB_REPAIR_ACK_STORAGE_KEY, CTDB_REPAIR_ACK_VALUE);
    } else {
      window.localStorage.removeItem(CTDB_REPAIR_ACK_STORAGE_KEY);
    }
  } catch {
    // localStorage 不可用：确认只在本次会话内生效；门禁/弹窗逻辑不变。
  }
}

/**
 * A0 档案盒：CD TOC 强去重指纹（FNV-1a 32 位，确定性、不依赖 crypto）。
 *
 * 同一张 CD 的 TOC（轨道数/leadout/每轨 start/length）稳定 → 同一 `matchKey`；
 * 重复抓轨归并到同一张档案卡。48 位以上精度不足的碰撞概率对本地档案可接受（A0），
 * 更严格的 AR/MB DiscID 归并留待 P1。
 */
function archiveTocFingerprint(toc: CdTocDto): string {
  const raw = `${toc.audioTrackCount}|${toc.dataTrackCount}|${toc.leadoutLba}|${toc.totalFrames}|${toc.tracks
    .map((track) => `${track.number}:${track.startLba}:${track.lengthFrames}`)
    .join(",")}`;
  let hash = 0x811c9dc5;
  for (let index = 0; index < raw.length; index += 1) {
    hash ^= raw.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return `cd:toc:${hash.toString(16).padStart(8, "0")}`;
}

/**
 * R125：抓取任务状态改由 `cdRipJobsReducer` 按盘保存（见 `lib/parallelRipJobs.ts`）；
 * 旧模块级「已展示 jobId」去重不再需要（切页/切盘由 reducer 的 last 按盘恢复）。
 */

interface RipForm {
  wholeImage: boolean;
  splitTracks: boolean;
  keepHtoa: boolean;
  flacLevel: number;
  accurateRip: boolean;
  ctdb: boolean;
  /** R104：CTDB 云端纠错（默认开；首次需风险确认，确认后持久记住）。 */
  ctdbRepair: boolean;
  /** R95：paranoid 级别 0..3（cyanrip `-P`）。 */
  paranoiaLevel: number;
  /** R95/R96：paranoia 的「连续无进展验证轮次」上限 5..50（cyanrip `-r`）。 */
  maxRetries: number;
  /** R96/R225：整轨重复校验次数 0 或 2..5（cyanrip `-Z`；0 = 关闭、单遍读取）。 */
  repeatRips: number;
  /** R95：首轮失败后的整盘重抓轮数 0..2（0 = 关闭自动重抓）。 */
  maxRetryRounds: number;
  /** R128：抓轨/verify/repair 完成后生成 SHA256SUMS.txt（默认开）。 */
  generateSha256Manifest: boolean;
  offsetMode: "auto" | "manual";
  /**
   * 手动读偏移（字符串态）：`<input type="number">` 不拦截按钮提交，小数/超 i32/NaN 会
   * 触发无 `[CODE]` 的 serde 反序列化错误（R60 Major 6）。提交前用 `parseManualOffset` 校验。
   */
  offsetInput: string;
}

const DEFAULT_FORM: RipForm = {
  wholeImage: true,
  splitTracks: false,
  keepHtoa: true,
  flacLevel: 5,
  accurateRip: true,
  ctdb: true,
  // R104：CTDB 云端纠错默认开启。安全门禁不放宽：首次开始抓轨需
  // 一次风险确认（localStorage 持久记住），之后不再每次弹窗；仅另存 patched
  // WAV 作为证据，最终 FLAC/CUE/log 由复核通过的修复后 PCM 重新编码。
  ctdbRepair: true,
  // R95/R96：默认 paranoid 3、-r 10、-Z 2、自动重抓 2 轮（与后端默认值一致）。
  paranoiaLevel: 3,
  maxRetries: 10,
  repeatRips: 2,
  maxRetryRounds: 2,
  // R128：音频产物默认生成 SHA256SUMS.txt（verify 不通过时后端仍不会生成成功清单）。
  generateSha256Manifest: true,
  offsetMode: "auto",
  offsetInput: "0",
};

/** 元数据编辑表单（MB release 选择后自动填充；CD-TEXT 作为兜底预填）。 */
interface MetadataForm {
  album: string;
  albumArtist: string;
  date: string;
  catalog: string;
  /** 逐轨标题（轨道号 → 标题）。 */
  titles: Record<number, string>;
}

const EMPTY_METADATA_FORM: MetadataForm = {
  album: "",
  albumArtist: "",
  date: "",
  catalog: "",
  titles: {},
};

/** Tab 键可达的复制按钮（路径/SHA-256/错误原文）。 */
function CopyButton({ text, label }: { text: string; label: string }) {
  // R60 Nit 13：卸载守卫（异步复制回调不再 setState）+ 失败态文案。
  const [status, setStatus] = useState<"idle" | "ok" | "fail">("idle");
  const timerRef = useRef<number | null>(null);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    };
  }, []);
  return (
    <button
      type="button"
      className="btn small ghost"
      aria-label={tr("复制{0}", label)}
      title={tr("复制{0}", label)}
      onClick={() => {
        void copyText(text).then((ok) => {
          if (!mountedRef.current) return;
          setStatus(ok ? "ok" : "fail");
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            timerRef.current = null;
            if (mountedRef.current) setStatus("idle");
          }, 1500);
        });
      }}
    >
      {status === "ok" ? tr("已复制") : status === "fail" ? tr("复制失败") : tr("复制")}
    </button>
  );
}

/**
 * CD 抓轨页（R55）：真实流程。
 *
 * 流程：工具检查 → 选择光驱/读取曲目（只读）→ 元数据查询（MB 候选/封面缓存，离线不阻断）
 * → 抓轨设置 → 启动抓轨（监听 `cd://event`）→ 取消 → 结果（AR/CTDB/产物/log）。
 *
 * 安全/诚实边界：
 * - 首次进入只调用 `cd_list_drives` / `cd_tool_status`（只读文件元数据 + 光驱枚举，不读盘）；
 * - TOC 探测、元数据查询、抓轨全部由用户显式点击触发；
 * - 所有数值来自后端，缺失一律显示「未知/未校验」，**不伪造** TOC/CRC/AR/CTDB；
 * - 事件监听在卸载时 unlisten；任务 id 过滤旧任务迟到事件。
 */
export function CdPanel({ onGoToDeps, fixedDrive, mediaRevision, selfTestBusy }: CdPanelProps) {
  const { can, isWebUi } = useHostCapabilities();
  const canRecordArchive = !isWebUi && can("archive_record");
  const canOpenOutputDir = can("open_output_dir");
  /**
   * WebUI 与桌面 GUI 共用本页，但能力注册表中以下命令仅桌面 GUI 可用：
   * CD 元数据查询/设置、读偏移校准/官方偏移表自动更新。WebUI 不渲染入口、也不发 IPC，
   * 避免出现点击必失败的「死按钮」；桌面端仍按同一份能力快照正常可用。
   */
  const canLookupCdMetadata = can("cd_lookup_metadata");
  const canReadCdMetadataSettings = can("cd_metadata_settings_get");
  const canSaveCdMetadataSettings = can("cd_metadata_settings_set");
  const canUseCdMetadataSettings =
    canReadCdMetadataSettings && canSaveCdMetadataSettings;
  const canUseCdCalibration = can("cd_auto_calibrate");
  const [calibrationBusy, setCalibrationBusy] = useState(false);
  const toast = useToast();
  const [showRipParams, setShowRipParams] = useState(false);
  const { latest: discEvent } = useDiscEventsContext();
  // D8：应用内只有 GlobalTaskMonitorProvider 一处租约轮询；本页消费同一快照。
  // 仅脱离 Provider 时 useSharedDriveLeases 才启用内部可选 fallback（互斥，不双轮询）。
  const { leases, byDrive: leasesByDrive } = useSharedDriveLeases(discEvent?.seq);
  const mountedRef = useRef(true);
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // ─── 工具 / 光驱 ─────────────────────────────────────────────────────
  const [tools, setTools] = useState<CdToolStatusDto | null>(null);
  const [toolsError, setToolsError] = useState<string | null>(null);
  /** 工具状态是否仍在读取：首屏 `tools===null` 时不得当成「缺组件」报警。 */
  const [toolsChecking, setToolsChecking] = useState(true);
  const [drives, setDrives] = useState<CdDriveDto[]>([]);
  const [drivesError, setDrivesError] = useState<string | null>(null);
  /**
   * D12：当前光驱来自全应用唯一 store（光盘页槽位 / 硬件页 / 抓取页 / 高级页共用）。
   * 光盘中枢会按物理光驱挂载独立 keep-alive 实例并传 `fixedDrive` 锁定该实例的盘
   * （多驱并发各盘独立 TOC/校准状态不串台）；未绑定（独立挂载/单测）时才跟随全局选择。
   */
  const selectedDrive = useSelectedDrive();
  const drive = fixedDrive ?? selectedDrive ?? "";
  const driveRef = useRef(drive);
  const selectedDriveRef = useRef(selectedDrive);
  const [discScope, setDiscScope] = useState<CdDiscScope>(() => ({ drive, probeGeneration: 0 }));
  const discScopeRef = useRef(discScope);
  const pendingStartRef = useRef<CdDiscScope | null>(null);
  const isCurrentDisc = useCallback(
    () => mountedRef.current && discScope.drive === drive && discScopeRef.current === discScope,
    [discScope, drive],
  );

  // ─── 探测 / 元数据 ───────────────────────────────────────────────────
  // 缓存命中只在「缓存盘符 == 当前生效盘符」时恢复；盘符已切换则不展示别盘 TOC。
  const cachedProbe = cdProbeCache.last;
  const initialCacheHit =
    cachedProbe !== null &&
    cachedProbe.drive === drive &&
    cachedProbe.probe.drive === drive &&
    !(discEvent !== null &&
      discEvent.event.drive === drive &&
      discEvent.event.kind !== "updated" &&
      discEvent.at >= cachedProbe.at)
      ? cachedProbe
      : null;
  const [probeResult, setProbe] = useState<CdProbeDto | null>(() => initialCacheHit?.probe ?? null);
  const probe = discScope.drive === drive ? probeResult : null;
  // 返回光盘首页只收起工作区，保留本盘曲目、手工编辑和输出目录。
  const [workspaceOpen, setWorkspaceOpen] = useState(initialCacheHit !== null);
  /**
   * 后端 `probe.diagnostics` 中 stage=cyanrip 的条目是**整盘抓取启动前拒绝**的
   * 明确提示（stock cyanrip 无法按 TOC 读取末音频轨），不是普通非致命诊断：
   * 直接展示并阻止开始抓轨；只读探测、元数据查询与较早音轨校准不受影响。
   */
  const cyanripProbeLimits = useMemo(
    () =>
      (probe?.diagnostics ?? []).filter(
        (diagnostic) => diagnostic.stage === CD_PROBE_STAGE_CYANRIP,
      ),
    [probe],
  );
  /** 其余可折叠的非致命诊断；cyanrip 整盘边界提示不混入其中。 */
  const otherProbeDiagnostics = useMemo(
    () =>
      (probe?.diagnostics ?? []).filter(
        (diagnostic) => diagnostic.stage !== CD_PROBE_STAGE_CYANRIP,
      ),
    [probe],
  );
  const cyanripProbeBlockMessage = useMemo(() => {
    const message = cyanripProbeLimits.map((diagnostic) => diagnostic.message).join("\n");
    return message !== ""
      ? message
      : tr("当前光盘的末条音轨超出 cyanrip 整盘读取范围，已阻止开始抓轨。");
  }, [uiLanguage(), cyanripProbeLimits]);
  const cyanripProbeBlocked = cyanripProbeLimits.length > 0;
  const [probeAt, setProbeAt] = useState<Date | null>(() => initialCacheHit?.at ?? null);
  const [probeBusy, setProbeBusy] = useState(false);
  const [probeError, setProbeError] = useState<string | null>(null);
  /** 当前 TOC 是否来自切页前缓存（重新探测/清空后复位；用于「可能已过期」提示）。 */
  const [probeFromCache, setProbeFromCache] = useState<boolean>(() => initialCacheHit !== null);
  const [metadata, setMetadata] = useState<CdMetadataDto | null>(null);
  const [metadataBusy, setMetadataBusy] = useState(false);
  const [metadataError, setMetadataError] = useState<string | null>(null);
  const [fetchCover, setFetchCover] = useState(true);
  /** R89：当前选中的候选（source + id；用于候选单选高亮与 MBID 映射）。 */
  const [selectedCandidate, setSelectedCandidateState] = useState<{
    source: CdMetadataSourceDto;
    id: string;
    /** R100：来源页面 URL（平台 URL 源写 log/结果用；其它来源为 null）。 */
    url: string | null;
  } | null>(null);
  const [form, setForm] = useState<MetadataForm>(EMPTY_METADATA_FORM);
  /** R89：用户是否手工修改过元数据（切换候选需要覆盖确认）。 */
  const [formTouched, setFormTouched] = useState(false);
  /** R89：待确认的候选切换（用户已手工修改表单时）。 */
  const [pendingCandidate, setPendingCandidate] = useState<CdMetadataCandidateDto | null>(null);
  /** R89：元数据源设置（自动查询/iTunes/Discogs token 是否配置）。 */
  const [metadataSettings, setMetadataSettings] = useState<CdMetadataSettingsDto | null>(null);
  const [settingsLoading, setSettingsLoading] = useState(true);
  /** R91：按名称搜索（iTunes album/song；不涉及 DiscID）。 */
  const [searchText, setSearchText] = useState("");
  const [searchEntity, setSearchEntity] = useState<CdMetadataSearchEntity>("album");
  const [searchBusy, setSearchBusy] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [searchResult, setSearchResult] = useState<CdMetadataSearchDto | null>(null);
  /** R92：实验性平台 URL（默认关；手动点击联网查询；结果需用户确认后才填表）。 */
  const [platformUrlInput, setPlatformUrlInput] = useState("");
  const [platformBusy, setPlatformBusy] = useState(false);
  const [platformError, setPlatformError] = useState<string | null>(null);
  const [platformResult, setPlatformResult] = useState<CdMetadataDto | null>(null);
  /** R108：Bangumi 应用结果（曲目/表单需要覆盖确认时暂存）。 */
  const [pendingBangumiApply, setPendingBangumiApply] = useState<BangumiApplyResult | null>(null);
  /** R108：Bangumi 应用后的封面缓存路径（作为本次抓轨 coverPath；其它来源应用时清空）。 */
  const [bangumiCoverPath, setBangumiCoverPath] = useState<string | null>(null);
  /** R108：Bangumi 应用说明（填入字段/曲目表是否可用）。 */
  const [bangumiAppliedNote, setBangumiAppliedNote] = useState<string | null>(null);
  /** R107：用户选择的歌词（从「获取歌词」候选/手动导入；随抓轨请求回传）。 */
  const [ripLyrics, setRipLyrics] = useState<CdRipLyricsDto | null>(null);

  // ─── 抓轨设置 ────────────────────────────────────────────────────────
  const [ripForm, setRipForm] = useState<RipForm>(DEFAULT_FORM);
  const [outputDir, setOutputDir] = useState<string>(() => {
    try {
      return window.localStorage.getItem(OUTPUT_DIR_STORAGE_KEY) ?? "";
    } catch {
      return "";
    }
  });
  /** 手动编辑路径后离开输入框即持久化（与开始抓轨时的写入同一口径）。 */
  const persistOutputDir = () => {
    try {
      window.localStorage.setItem(OUTPUT_DIR_STORAGE_KEY, outputDir.trim());
    } catch {
      // localStorage 不可用（隐私模式）不影响抓轨，仅失去目录记忆。
    }
  };

  // ─── R125：按光驱多抓取任务状态（每盘独立；切盘不丢另一盘）────────────
  const [cdJobs, setCdJobs] = useState(EMPTY_CD_RIP_JOBS);
  const cdJobsRef = useRef(EMPTY_CD_RIP_JOBS);
  const cdStatusSyncIdRef = useRef(0);
  const taskSnapshotRevisionRef = useRef(0);
  // 同一批次内的事件和点击也要读到最新任务，避免重复发送启动或取消命令。
  const dispatchCdJobs = useCallback((action: CdRipSnapshotAction) => {
    const next = cdRipSnapshotReducer(cdJobsRef.current, action);
    cdJobsRef.current = next;
    setCdJobs(next);
  }, []);
  /** 当前选中光驱的抓取视图（其它盘的并行任务保存在 reducer 里，切回即可查看）。 */
  const cdJob = getCdRipJob(cdJobs, drive);
  const jobId = cdJob.jobId;
  const running = isCdRipJobRunning(cdJob);
  const canStartRip = canStartCdRipJob(cdJob);
  const cdTerminal = cdJob.terminal !== null;
  const progress = cdJob.progress ?? cdJob.active;
  /** 当前盘最近一次结果/错误（来自 reducer 的 last，按盘保留）。 */
  const lastJob = cdJob.last?.jobId === jobId ? cdJob.last : null;
  const result = lastJob !== null && lastJob.ok ? lastJob.result : null;
  const jobError =
    lastJob === null
      ? null
      : lastJob.ok
        ? null
        : lastJob.error !== null
          ? `[${lastJob.error.code}] ${lastJob.error.message}`
          : tr("[CD_INTERNAL_ERROR] 抓轨已结束但未收到结果");
  const startBusy = cdJob.startBusy;
  const cancelBusy = cdJob.cancelBusy;
  /** 启动前输入校验/最近启动错误（当前页展示；任务态/进度/结果由 reducer 按盘保存）。 */
  const [startError, setStartError] = useState<string | null>(null);

  /** R56：同盘播放占用冲突（[DRIVE_BUSY]）→ 弹窗「先停止播放并继续？」。 */
  const [driveConflict, setDriveConflict] = useState<{ message: string; drive: string } | null>(
    null,
  );
  /** 冲突弹窗里「停止播放并继续」的处理中状态。 */
  const [stopPlaybackBusy, setStopPlaybackBusy] = useState(false);
  /**
   * 已消费的 `disc://event` seq（应用级 Provider 共享）。
   *
   * R60 Minor 9：初值取当前 seq——切回 CD 页重新挂载时不重放历史事件（旧实现初值 -1 会多
   * 触发一次 `refreshDrives()`）。
   */
  const handledDiscEventSeqRef = useRef<number>(discEvent?.seq ?? -1);
  /** R60 Major 3：元数据查询代际（探测失效/换盘/重新查询时递增）。 */
  const metadataSeqRef = useRef(0);
  const searchSeqRef = useRef(0);
  const platformSeqRef = useRef(0);
  /** R60 Nit 13：冲突弹窗焦点管理（打开时聚焦弹窗、关闭时归还焦点）。 */
  const conflictDialogRef = useRef<HTMLDivElement | null>(null);
  const conflictReturnFocusRef = useRef<HTMLElement | null>(null);
  /** R104：CTDB 云端纠错风险确认弹窗 + 持久确认状态（localStorage 一次性）。 */
  const [repairConfirmOpen, setRepairConfirmOpen] = useState(false);
  const [ctdbRepairAcknowledged, setCtdbRepairAcknowledged] = useState<boolean>(() =>
    readCtdbRepairAcknowledged(),
  );
  const ctdbRepairAckRef = useRef(ctdbRepairAcknowledged);

  /** R104：持久记住用户的 CTDB repair 风险确认（之后不再每次弹窗）。 */
  const acknowledgeCtdbRepair = useCallback(() => {
    ctdbRepairAckRef.current = true;
    setCtdbRepairAcknowledged(true);
    writeCtdbRepairAcknowledged(true);
  }, []);

  /** R104：重置风险确认（下次开始抓轨重新弹窗；用于重新阅读风险说明）。 */
  const resetCtdbRepairAcknowledged = useCallback(() => {
    ctdbRepairAckRef.current = false;
    setCtdbRepairAcknowledged(false);
    writeCtdbRepairAcknowledged(false);
  }, []);

  /**
   * 输出根目录「浏览…」：系统目录选择器（`dialog_pick_folder`）。
   *
   * - 用户取消返回 `null`：不提示、不改值；
   * - 只写回输入框，**不自动开始抓轨**（绝对路径校验/风险确认/tool 门禁流程不变）；
   * - 选择器不可用/路径过长：toast 展示错误原文（可复制），仍可手输。
   */
  const pickOutputDir = useCallback(async () => {
    const current = outputDir.trim();
    try {
      const picked = await dialogPickFolder({
        title: tr("选择 CD 输出根目录"),
        defaultPath: isAbsoluteMediaPath(current) ? current : null,
      });
      if (picked === null) return;
      setOutputDir(picked);
      if (startError !== null) setStartError(null);
    } catch (error) {
      toast.pushError(
        tr("打开目录选择器失败"),
        error,
        tr("仍可手动输入输出根目录。"),
        "user",
      );
    }
  }, [outputDir, startError, toast]);

  const toolSummary = useMemo(() => toolStatusSummary(tools), [uiLanguage(), tools]);
  /** tools 尚未返回，且没有明确失败：属于「加载中」，不报警。 */
  const toolsLoading = tools === null && toolsChecking;
  /** 只有后端明确报告缺失（已有状态且 ready=false）才算缺组件。 */
  const toolsMissing = tools !== null && !tools.ready;

  const refreshTools = useCallback(async () => {
    setToolsError(null);
    setToolsChecking(true);
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      if (mountedRef.current) setToolsChecking(false);
      return;
    }
    try {
      const status = await cdToolStatus();
      if (mountedRef.current) setTools(status);
    } catch (error) {
      if (mountedRef.current) setToolsError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setToolsChecking(false);
    }
  }, []);

  /** 切走光驱工作区时丢弃在途界面操作；已提交的抓轨任务仍由原光驱跟踪。 */
  const invalidateDiscRequests = useCallback((scope: CdDiscScope) => {
    discScopeRef.current = scope;
    setDiscScope(scope);
    metadataSeqRef.current += 1;
    searchSeqRef.current += 1;
    platformSeqRef.current += 1;
    setProbeBusy(false);
    setMetadataBusy(false);
    setSearchBusy(false);
    setPlatformBusy(false);
    setDriveConflict(null);
    setStopPlaybackBusy(false);
    setRepairConfirmOpen(false);
    setStartError(null);
    const pending = pendingStartRef.current;
    if (pending !== null) {
      pendingStartRef.current = null;
      dispatchCdJobs({ type: "startFailed", drive: pending.drive, error: null, now: Date.now() });
    }
  }, [dispatchCdJobs]);

  /** 介质变化或重探时，清空依赖旧 TOC 的界面数据。 */
  const clearDiscProbeState = useCallback((nextDrive: string) => {
    const previous = discScopeRef.current;
    const scope = { drive: nextDrive, probeGeneration: previous.probeGeneration + 1 };
    invalidateDiscRequests(scope);
    setProbe(null);
    setProbeAt(null);
    setProbeError(null);
    setMetadata(null);
    setMetadataError(null);
    setSelectedCandidateState(null);
    setPendingCandidate(null);
    setFormTouched(false);
    setForm(EMPTY_METADATA_FORM);
    setSearchResult(null);
    setSearchError(null);
    setPlatformUrlInput("");
    setPlatformError(null);
    setPlatformResult(null);
    // R108：换盘/重探测时清空 Bangumi 应用状态（封面路径只对当前盘有效）。
    setPendingBangumiApply(null);
    setBangumiCoverPath(null);
    setBangumiAppliedNote(null);
    setRipLyrics(null);
    if (cdProbeCache.last?.drive === previous.drive) clearCdProbeCache();
    setProbeFromCache(false);
    return scope;
  }, [invalidateDiscRequests]);

  // 直接订阅全局选择，覆盖外部切盘以及 A → B → A 被 React 合并渲染的情况。
  useLayoutEffect(() => {
    const syncDrive = () => {
      const selection = getSelectedDrive();
      const selectionChanged = selection !== selectedDriveRef.current;
      selectedDriveRef.current = selection;
      const nextDrive = fixedDrive ?? selection ?? "";
      driveRef.current = nextDrive;
      if (nextDrive !== discScopeRef.current.drive) {
        clearDiscProbeState(nextDrive);
      } else if (fixedDrive !== undefined && selectionChanged) {
        // 中枢保活每台光驱，切走时保留已填数据，作废尚未完成的请求。
        invalidateDiscRequests({ ...discScopeRef.current });
      }
    };
    const unsubscribe = subscribeSelectedDrive(syncDrive);
    syncDrive();
    return unsubscribe;
  }, [clearDiscProbeState, fixedDrive, invalidateDiscRequests]);

  /** R89：元数据源设置读取（损坏 → 后端回退默认值 + warning，不阻塞 CD 页）。 */
  const refreshMetadataSettings = useCallback(async () => {
    if (!canReadCdMetadataSettings) {
      setSettingsLoading(false);
      return;
    }
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setSettingsLoading(false);
      return;
    }
    try {
      const settings = await cdMetadataSettingsGet();
      if (mountedRef.current) {
        setMetadataSettings(settings);
        setSettingsLoading(false);
      }
    } catch (error) {
      // 设置读取失败不阻塞 CD 页：自动查询行为按默认关闭处理，并提示一次。
      if (mountedRef.current) {
        setSettingsLoading(false);
        setMetadataSettings((current) => current ?? null);
        toast.push({
          source: "system",
          kind: "warn",
          title: tr("读取元数据设置失败"),
          message: toErrorMessage(error),
        });
      }
    }
  }, [canReadCdMetadataSettings, toast]);

  const refreshDrives = useCallback(async () => {
    // 固定光驱页沿用上层的枚举。隐藏的 CD 工作区也不能在每次换盘时重查全部光驱。
    if (fixedDrive !== undefined) return;
    setDrivesError(null);
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setDrives([]);
      return;
    }
    try {
      const list = await cdListDrives();
      if (!mountedRef.current) return;
      setDrives(list);
      // 独立挂载：无选择/所选盘已消失 → 回退首个可用光驱（只写全局 store，不探测/UAC）。
      const current = getSelectedDrive();
      const next =
        list.length === 0
          ? null
          : current !== null && list.some((item) => item.drive === current)
            ? current
            : list[0].drive;
      if (next !== current) setSelectedDrive(next);
    } catch (error) {
      if (mountedRef.current) setDrivesError(toErrorMessage(error));
    }
  }, [fixedDrive]);

  /** 当前选中光驱上的设备租约（同盘探测/抓轨置灰；其它盘并行不阻塞）。 */
  const driveLease = drive === "" ? undefined : leasesByDrive.get(drive);
  const selectedLease =
    cdTerminal && driveLease?.kind === "cdRip" && driveLease.jobId === jobId
      ? undefined
      : driveLease;

  /** 按盘合并任务快照，查询发出时记录各盘的本地进度版本。 */
  const [checkingJob, setCheckingJob] = useState(false);
  const [checkJobError, setCheckJobError] = useState<string | null>(null);
  const syncJobStatus = useCallback(async (manual = false) => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    if (manual) {
      setCheckingJob(true);
      setCheckJobError(null);
    }
    const request = { id: ++cdStatusSyncIdRef.current, byDrive: cdJobsRef.current.byDrive };
    const revision = taskSnapshotRevisionRef.current;
    const requestedAt = Date.now();
    try {
      const status = await cdJobStatus();
      if (!mountedRef.current || revision !== taskSnapshotRevisionRef.current) return;
      dispatchCdJobs({
        type: "sync",
        active: status.active,
        last: status.last,
        now: requestedAt,
        request,
      });
      setCheckJobError(null);
    } catch (error) {
      if (manual && mountedRef.current && revision === taskSnapshotRevisionRef.current &&
          request.id === cdStatusSyncIdRef.current) setCheckJobError(toErrorMessage(error));
    } finally {
      if (manual && mountedRef.current) setCheckingJob(false);
    }
  }, [dispatchCdJobs]);

  useEffect(() => subscribeWebUiTaskSnapshot(({ status, requestedAt }) => {
    taskSnapshotRevisionRef.current += 1;
    dispatchCdJobs({ type: "webUiSnapshot", status: status.cdJob, requestedAt });
  }), [dispatchCdJobs]);

  // A0：已落库/正在落库的 jobId（同一终态事件可能重复抵达；后端另有 jobId 幂等兜底）。
  const archiveRecordedJobsRef = useRef<Set<string>>(new Set());

  /**
   * A0 档案盒：CD 抓轨**成功**终态自动落库（失败/取消不建卡，避免噪音）。
   *
   * - 只读 `cd_job_status` 快照（不改变抓轨行为/结果展示）；
   * - 档案写失败只 toast 警告，不阻断抓轨结果；
   * - 强键 = TOC 指纹（同盘重复抓轨追加 capture，不新增卡），由后端归并。
   */
  const recordCdRipToArchive = useCallback(
    async (jobId: string, driveForJob: string) => {
      if (!canRecordArchive) return;
      if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
      // 多光驱时每个 CdPanel 实例都会收到全部事件：只让绑定该盘的实例落库一次。
      if (driveRef.current === "" || driveForJob !== driveRef.current) return;
      if (archiveRecordedJobsRef.current.has(jobId)) return;
      archiveRecordedJobsRef.current.add(jobId);
      try {
        const status = await cdJobStatus();
        const last = status.last.find((job) => job.jobId === jobId);
        if (last === undefined || !last.ok || last.result === null) return;
        const result = last.result;
        if (isStagedCapture(result.outputDir)) return;
        const tocTracks = new Map(result.toc.tracks.map((track) => [track.number, track]));
        const outputs = result.outputs.map((output) => ({
          kind: output.kind,
          path: output.path,
          fileName: output.fileName,
          sizeBytes: output.sizeBytes,
          sha256: output.sha256,
        }));
        const totalBytes = outputs.reduce((total, output) => total + (output.sizeBytes ?? 0), 0);
        const record: ArchiveRecordInput = {
          jobId,
          kind: "cd",
          mode: "cdFlac",
          status: "success",
          title: result.albumTitle?.trim() || `Audio CD ${result.drive}`,
          volumeLabel: result.albumTitle,
          discId: null,
          discIdSource: "tocHash",
          matchKey: archiveTocFingerprint(result.toc),
          isUhd: null,
          titleCount: result.toc.audioTrackCount,
          sizeBytes: totalBytes > 0 ? totalBytes : null,
          drive: result.drive,
          driveModel: result.driveModel,
          startedAt: last.startedAt,
          finishedAt: last.finishedAt,
          elapsedMs: result.elapsedMs,
          sourceKind: "disc",
          sourcePath: null,
          outputDir: result.outputDir,
          titles: [],
          tracks: result.tracks.map((track) => {
            const tocTrack = tocTracks.get(track.number);
            return {
              number: track.number,
              title: track.title,
              durationSeconds:
                tocTrack !== undefined ? Math.round(tocTrack.lengthFrames / 75) : null,
              arV1: track.arV1,
              arV2: track.arV2,
              eacCrc: track.eacCrc,
              copyOk: track.copyOk,
            };
          }),
          cuePath: result.outputs.find((output) => output.kind === "cue")?.path ?? null,
          outputs,
          manifestPath: result.manifestPath,
          manifestFiles: result.manifestFiles,
          manifestSkippedReason: result.manifestSkippedReason,
          manifestError: result.manifestError,
          warnings: result.warnings,
          error: null,
          titlesCompleted: null,
          titlesTotal: null,
          verification: cdArchiveVerificationSummary(result),
          coverPath: null,
        };
        await archiveRecord(record);
        notifyArchiveChanged();
      } catch (error) {
        toast.pushError(
          tr("档案未记录"),
          error,
          tr("抓轨文件已保存在本机。"),
          "task",
        );
      }
    },
    [canRecordArchive, toast],
  );

  const handleCdEvent = useCallback(
    (event: CdProgressEventDto) => {
      // R125：所有盘的合法事件都按 jobId+drive 写入对应盘槽位（不再被单一 jobId 过滤丢弃）。
      dispatchCdJobs({ type: "event", event, now: Date.now() });
      if (isCdRipTerminalPhase(event.phase)) {
        // 读一次状态把该 job 的终态结果（last）落到对应盘；不影响其它盘。
        void syncJobStatus();
        // A0：CD 成功终态自动落库（失败只 toast 警告，不影响抓轨结果）。
        if (event.phase === "done") {
          void recordCdRipToArchive(event.jobId, event.drive);
        }
      }
    },
    [dispatchCdJobs, recordCdRipToArchive, syncJobStatus],
  );

  const { listenError } = useCdProgress(handleCdEvent);

  // 首次进入：只读枚举光驱 + 工具状态 + CD 元数据设置 + 接管可能已存在的任务。
  useEffect(() => {
    void refreshTools();
    void refreshDrives();
    void refreshMetadataSettings();
    void syncJobStatus();
  }, [refreshDrives, refreshMetadataSettings, refreshTools, syncJobStatus]);

  const lastMediaRevision = useRef(mediaRevision);
  useLayoutEffect(() => {
    if (mediaRevision === lastMediaRevision.current) return;
    lastMediaRevision.current = mediaRevision;
    clearDiscProbeState(drive);
    setWorkspaceOpen(false);
    setShowRipParams(false);
  }, [clearDiscProbeState, drive, mediaRevision]);

  // R56：插/弹盘事件（应用级 `disc://event`）→ 自动刷新光驱下拉；当前光驱的盘被换掉时
  // 清空旧的 TOC/元数据（弹盘时正在抓取该盘的任务由 DiscEventsProvider 自动取消并提示）。
  useLayoutEffect(() => {
    if (mediaRevision !== undefined || discEvent === null || discEvent.seq === handledDiscEventSeqRef.current) return;
    handledDiscEventSeqRef.current = discEvent.seq;
    const event = discEvent.event;
    if (event.kind === "inserted" || event.kind === "ejected") {
      if (event.drive === driveRef.current) {
        clearDiscProbeState(event.drive);
        setWorkspaceOpen(false);
        setShowRipParams(false);
      } else if (cdProbeCache.last?.drive === event.drive) clearCdProbeCache();
    }
    void refreshDrives();
  }, [clearDiscProbeState, discEvent, mediaRevision, refreshDrives]);

  // ─── 读取曲目 ────────────────────────────────────────────────────────
  const probeDisc = useCallback(async () => {
    if (!isCurrentDisc()) return;
    if (drive === "") {
      setProbeError(tr("[CD_INVALID_DRIVE] 请先选择光驱"));
      return;
    }
    const scope = clearDiscProbeState(drive);
    const isCurrentProbe = () => mountedRef.current && discScopeRef.current === scope;
    setProbeBusy(true);
    try {
      const value = await cdProbeToc(drive);
      if (!isCurrentProbe()) return;
      if (value.drive !== drive) {
        setProbeError(tr("[CD_INVALID_DRIVE] 曲目列表属于其他光驱，请重新读取曲目。"));
        return;
      }
      const at = new Date();
      cdProbeCache.last = { drive, probe: value, at };
      setWorkspaceOpen(true);
      setProbe(value);
      setProbeAt(at);
      // CD-TEXT 兜底预填（真实文本；没有则留空，不伪造）。
      const titles: Record<number, string> = {};
      for (const track of value.cdText?.tracks ?? []) {
        if (track.title !== null && track.title.trim() !== "") titles[track.number] = track.title;
      }
      setForm({
        album: value.cdText?.title ?? "",
        albumArtist: value.cdText?.performer ?? "",
        date: "",
        // CATALOG 只接受 12/13 位数字 UPC/EAN（12 位自动补前导 0）；其它 CD-TEXT 值留空
        // （仅展示），绝不把厂牌目录号写进 CUE。
        catalog: normalizeUpcEan(value.cdText?.upcEan ?? "") ?? "",
        titles,
      });
      // R91：搜索框用 CD-TEXT 预填（真实文本；用户仍可改）。
      const searchSeed = [value.cdText?.performer, value.cdText?.title]
        .map((part) => part?.trim() ?? "")
        .filter((part) => part !== "")
        .join(" ");
      if (searchSeed !== "") {
        setSearchText((current) => (current.trim() === "" ? searchSeed : current));
      }
      // R89：`autoLookupMetadata`（默认关）——探测成功后自动查询；失败/离线只提示不阻断。
      autoLookupAfterProbeRef.current?.(value);
    } catch (error) {
      if (isCurrentProbe()) setProbeError(toErrorMessage(error));
    } finally {
      if (isCurrentProbe()) setProbeBusy(false);
    }
  }, [clearDiscProbeState, drive, isCurrentDisc]);

  // ─── 元数据查询（R89：多源候选 / 选择重取曲目 / 自动查询）──────────────
  /** 把后端返回的选中候选写入表单（缺省字段回退 CD-TEXT/空；不沿用上一候选的字段）。 */
  const applyMetadataSelection = useCallback(
    (data: CdMetadataDto, requestProbe: CdProbeDto) => {
      // R108：其它来源（MB/Discogs/iTunes/平台 URL）应用后，Bangumi 的封面/应用状态失效。
      setBangumiCoverPath(null);
      setBangumiAppliedNote(null);
      setPendingBangumiApply(null);
      const selected = data.selected;
      const cdText = requestProbe.cdText ?? null;
      if (selected === null) {
        setSelectedCandidateState(null);
        // 没有选中候选：保留/恢复 CD-TEXT 兜底预填（真实文本，不伪造）。
        if (cdText !== null) {
          const titles: Record<number, string> = {};
          for (const track of cdText.tracks) {
            if (track.title !== null && track.title.trim() !== "") {
              titles[track.number] = track.title;
            }
          }
          setForm((current) => ({
            album: current.album !== "" ? current.album : (cdText.title ?? ""),
            albumArtist:
              current.albumArtist !== "" ? current.albumArtist : (cdText.performer ?? ""),
            date: current.date,
            catalog: normalizeUpcEan(current.catalog) ?? "",
            titles: Object.keys(current.titles).length > 0 ? current.titles : titles,
          }));
        }
        return;
      }
      const candidate = selected.candidate;
      const audioNumbers = requestProbe.toc.tracks
        .filter((track) => track.kind === "audio")
        .map((track) => track.number);
      setSelectedCandidateState({
        source: candidate.source,
        id: candidate.id,
        url: candidate.sourceUrl,
      });
      setForm({
        album: candidate.title !== "" ? candidate.title : (cdText?.title ?? ""),
        // R60 Major 3：切换候选时缺省字段回退 CD-TEXT/空，不沿用上一候选字段。
        albumArtist: candidate.artist ?? cdText?.performer ?? "",
        date: candidate.date ?? "",
        // R60 Blocking 3：CATALOG 只接受 12/13 位数字 UPC/EAN；厂牌目录号不写入 CUE。
        catalog: normalizeUpcEan(candidate.barcode ?? "") ?? "",
        titles: mapMetadataTrackTitles(audioNumbers, selected.tracks),
      });
      setFormTouched(false);
    },
    [],
  );

  /** 文本搜索上下文（CD-TEXT 优先；用于 Discogs/iTunes 文本源合并）。 */
  const buildSearchQuery = useCallback((requestProbe: CdProbeDto): string | null => {
    const title = requestProbe.cdText?.title?.trim() ?? "";
    const artist = requestProbe.cdText?.performer?.trim() ?? "";
    const query = [artist, title].filter((part) => part !== "").join(" ").trim();
    return query === "" ? null : query;
  }, []);

  /** 执行一次多源元数据查询（手动/自动共用；代际 + 忙碌锁互斥）。 */
  const runMetadataLookup = useCallback(
    async (requestProbe: CdProbeDto, options?: { timeoutMs?: number }) => {
      if (!canLookupCdMetadata) return;
      const seq = (metadataSeqRef.current += 1);
      setMetadataBusy(true);
      setMetadataError(null);
      setPendingCandidate(null);
      try {
        const value = await cdLookupMetadata(
          requestProbe.toc,
          fetchCover,
          options?.timeoutMs ?? null,
          buildSearchQuery(requestProbe),
        );
        if (!mountedRef.current || seq !== metadataSeqRef.current) return;
        setMetadata(value);
        applyMetadataSelection(value, requestProbe);
      } catch (error) {
        if (mountedRef.current && seq === metadataSeqRef.current) {
          setMetadataError(toErrorMessage(error));
        }
      } finally {
        // R63 cd Major 2：finally 必须同样校验代际（旧请求不得提前解除新请求的忙碌锁）。
        if (mountedRef.current && seq === metadataSeqRef.current) setMetadataBusy(false);
      }
    },
    [applyMetadataSelection, buildSearchQuery, canLookupCdMetadata, fetchCover],
  );

  const lookupMetadata = useCallback(async () => {
    if (!isCurrentDisc()) return;
    if (probe === null) {
      setMetadataError(tr("请先读取曲目。"));
      return;
    }
    await runMetadataLookup(probe);
  }, [isCurrentDisc, probe, runMetadataLookup]);

  /**
   * R89：切换候选（按所选 release/候选重新获取曲目列表/专辑字段/封面）。
   *
   * 用户已手工修改表单时先弹覆盖确认（{@link pendingCandidate}），确认后覆盖。
   */
  const loadCandidate = useCallback(
    async (candidate: CdMetadataCandidateDto) => {
      if (!canLookupCdMetadata) return;
      if (probe === null) {
        setMetadataError(tr("请先读取曲目。"));
        return;
      }
      const seq = (metadataSeqRef.current += 1);
      setMetadataBusy(true);
      setMetadataError(null);
      setPendingCandidate(null);
      try {
        let value: CdMetadataDto;
        if (candidate.source === "musicBrainz") {
          // R89：MusicBrainz release 详情（曲目/字段/封面）。
          value = await cdLookupMetadataRelease(
            probe.toc,
            candidate.id,
            fetchCover,
            null,
          );
        } else {
          // R91/R90：iTunes（collectionId/trackId）、Discogs（release id）候选详情。
          value = await cdLookupMetadataCandidate(
            probe.toc,
            candidate.source,
            candidate.id,
            candidate.kind,
            fetchCover,
            null,
            buildSearchQuery(probe),
          );
        }
        if (!mountedRef.current || seq !== metadataSeqRef.current) return;
        setMetadata((current) => mergeMetadataSelection(current, value));
        applyMetadataSelection(value, probe);
      } catch (error) {
        if (mountedRef.current && seq === metadataSeqRef.current) {
          setMetadataError(toErrorMessage(error));
        }
      } finally {
        if (mountedRef.current && seq === metadataSeqRef.current) setMetadataBusy(false);
      }
    },
    [applyMetadataSelection, buildSearchQuery, canLookupCdMetadata, fetchCover, probe],
  );

  /** 候选单选：已手工修改 → 待确认；否则直接切换。 */
  const requestCandidateSwitch = useCallback(
    (candidate: CdMetadataCandidateDto) => {
      if (formTouched) {
        setPendingCandidate(candidate);
        return;
      }
      void loadCandidate(candidate);
    },
    [formTouched, loadCandidate],
  );

  /** 手动编辑元数据字段（标记 formTouched，供候选切换覆盖确认）。 */
  const updateFormField = useCallback(
    (update: (current: MetadataForm) => MetadataForm) => {
      setFormTouched(true);
      setForm((current) => update(current));
    },
    [],
  );

  /** R91：按名称搜索（iTunes album/song；不涉及 DiscID；失败只提示不阻断）。 */
  const runMetadataSearch = useCallback(async () => {
    if (!canLookupCdMetadata) return;
    const query = searchText.trim();
    if (query === "") {
      setSearchError(tr("请输入要搜索的专辑或曲目名称。"));
      return;
    }
    const seq = (searchSeqRef.current += 1);
    setSearchBusy(true);
    setSearchError(null);
    try {
      const result = await cdSearchMetadata(query, searchEntity, null);
      if (!mountedRef.current || seq !== searchSeqRef.current) return;
      setSearchResult(result);
    } catch (error) {
      if (mountedRef.current && seq === searchSeqRef.current) {
        setSearchError(toErrorMessage(error));
      }
    } finally {
      if (mountedRef.current && seq === searchSeqRef.current) setSearchBusy(false);
    }
  }, [canLookupCdMetadata, searchEntity, searchText]);

  /** R92：实验性平台 URL 解析（默认关；手动点击联网查询；结果经用户确认后才填表）。 */
  const runPlatformUrlLookup = useCallback(async () => {
    if (!isCurrentDisc()) return;
    if (!canLookupCdMetadata) return;
    if (probe === null) {
      setPlatformError(tr("请先读取曲目。"));
      return;
    }
    const url = platformUrlInput.trim();
    if (url === "") {
      setPlatformError(tr("请粘贴一个平台 URL（Apple Music / Spotify / 网易云单曲）"));
      return;
    }
    if (metadataSettings?.experimentalPlatformSources !== true) {
      setPlatformError(
        tr("请先在下方设置中开启实验性平台源。"),
      );
      return;
    }
    const seq = ++platformSeqRef.current;
    const isCurrentLookup = () => isCurrentDisc() && seq === platformSeqRef.current;
    setPlatformBusy(true);
    setPlatformError(null);
    setPlatformResult(null);
    try {
      const result = await cdLookupMetadataPlatformUrl(probe.toc, url, fetchCover, null, true);
      if (isCurrentLookup()) setPlatformResult(result);
    } catch (error) {
      if (isCurrentLookup()) setPlatformError(toErrorMessage(error));
    } finally {
      if (isCurrentLookup()) setPlatformBusy(false);
    }
  }, [
    canLookupCdMetadata,
    fetchCover,
    isCurrentDisc,
    metadataSettings?.experimentalPlatformSources,
    platformUrlInput,
    probe,
  ]);

  /** 用户确认：把平台 URL 解析结果填入表单/封面（不自动应用）。 */
  const applyPlatformResult = useCallback(() => {
    if (!isCurrentDisc() || platformResult === null || probe === null) return;
    setMetadata(platformResult);
    applyMetadataSelection(platformResult, probe);
    setPlatformResult(null);
  }, [applyMetadataSelection, isCurrentDisc, platformResult, probe]);

  /**
   * R108：把 Bangumi 音乐条目填入表单（专辑/艺术家/日期/封面路径 + 可用曲目）。
   *
   * - 用户已手工修改表单时先弹覆盖确认（与候选切换一致）；
   * - 曲目表缺失/多碟时不覆盖曲目（避免曲目错位），明确提示手动填写；
   * - 封面路径来自后端「应用时」写入的缓存文件；空则保持表单/抓轨封面为空。
   */
  const applyBangumiResult = useCallback(
    (result: BangumiApplyResult, force = false) => {
      if (!force && formTouched) {
        setPendingBangumiApply(result);
        return;
      }
      setPendingBangumiApply(null);
      const subject = result.report.subject;
      const cachePath = result.sidecar.cover.cachePath;
      setBangumiCoverPath(cachePath);
      const multiDisc = subject.tracks.some((track) => (track.disc ?? 1) > 1);
      const titles: Record<number, string> = {};
      if (!multiDisc) {
        for (const track of subject.tracks) {
          if (track.number > 0 && track.title.trim() !== "") {
            titles[track.number] = track.title;
          }
        }
      }
      setForm((current) => ({
        ...current,
        album: subject.displayName !== "" ? subject.displayName : current.album,
        albumArtist: subject.artist ?? current.albumArtist,
        date: subject.date ?? current.date,
        titles: Object.keys(titles).length > 0 ? titles : current.titles,
      }));
      setFormTouched(false);
      const filled = [
        tr("专辑/艺术家/日期"),
        cachePath !== null ? tr("封面路径") : tr("封面不可用（保持为空）"),
        Object.keys(titles).length > 0
          ? tr("{0} 条曲目", Object.keys(titles).length)
          : tr("曲目表未提供，需手动填写"),
      ];
      if (multiDisc) filled.push(tr("多碟曲目未自动填入，请手动核对"));
      const warnings = result.sidecar.warnings;
      setBangumiAppliedNote(
        tr("已应用 Bangumi（bgm.tv）：{0}。{1}", filled.join("、"), warnings.length > 0 ? warnings.join("；") : ""),
      );
    },
    [formTouched],
  );

  /** R108：CD 页 Bangumi 搜索预填（艺术家 + 专辑；只预填，不自动搜索）。 */
  const bangumiPrefill = useMemo(() => {
    const artist = (form.albumArtist || probe?.cdText?.performer || "").trim();
    const album = (form.album || probe?.cdText?.title || "").trim();
    return [artist, album].filter((part) => part !== "").join(" ");
  }, [form.album, form.albumArtist, probe]);

  /** R89：探测成功后自动查询（受 `autoLookupMetadata` 开关控制；失败只提示）。 */
  const autoLookupAfterProbeRef = useRef<((requestProbe: CdProbeDto) => void) | null>(null);
  useEffect(() => {
    autoLookupAfterProbeRef.current =
      canLookupCdMetadata && metadataSettings?.autoLookupMetadata === true
        ? (requestProbe) => {
            if (metadataSettings.autoLookupMetadata) void runMetadataLookup(requestProbe);
          }
        : null;
  }, [canLookupCdMetadata, metadataSettings, runMetadataLookup]);

  // ─── 启动 / 取消 ─────────────────────────────────────────────────────
  /** 当前选中的 MusicBrainz release MBID（非 MB 来源不伪造 MBID）。 */
  const selectedMusicbrainzId =
    selectedCandidate?.source === "musicBrainz" ? selectedCandidate.id : null;

  /** R100：当前选中候选的元数据来源（传给抓轨请求 → EAC log `Metadata source:` 行）。 */
  const selectedMetadataSource = useCallback((): CdMetadataSourceLogDto | null => {
    if (selectedCandidate === null) return null;
    return {
      source: selectedCandidate.source,
      id: selectedCandidate.id,
      label: metadataSourceLabel(selectedCandidate.source),
      url: selectedCandidate.url,
    };
  }, [selectedCandidate]);

  const buildMetadata = useCallback((): CdRipMetadataDto | null => {
    const tracks = (probe?.toc.tracks ?? [])
      .filter((track) => track.kind === "audio")
      .map((track) => {
        const title = form.titles[track.number]?.trim() ?? "";
        return title === "" ? { number: track.number } : { number: track.number, title };
      });
    const hasTitle = tracks.some((track) => track.title !== undefined);
    const album = form.album.trim();
    const albumArtist = form.albumArtist.trim();
    const date = form.date.trim();
    // R60 Blocking 3：CATALOG 归一化（12 位 UPC → 前导 0；非法 → 调用方已阻止提交）。
    const catalogInput = normalizeUpcEan(form.catalog);
    const catalog = catalogInput === null ? null : catalogInput;
    // R60 Major 5：只有**所有**字段都为空时才返回 null；旧实现「专辑名与曲名都空」就短路，
    // 会丢弃已填写的专辑艺术家/日期/目录号/MBID（这些是用户显式输入，不能静默丢）。
    const metadataSource = selectedMetadataSource();
    if (
      album === "" &&
      albumArtist === "" &&
      date === "" &&
      (catalog === null || catalog === "") &&
      selectedMusicbrainzId === null &&
      metadataSource === null &&
      !hasTitle
    ) {
      return null;
    }
    if (catalogInput === null) return null;
    return {
      album: album === "" ? null : album,
      albumArtist: albumArtist === "" ? null : albumArtist,
      date: date === "" ? null : date,
      catalog: catalog === "" ? null : catalog,
      musicbrainzAlbumId: selectedMusicbrainzId,
      // R100：来源只来自用户选中的候选；无选择不伪造。
      metadataSource,
      tracks,
    };
  }, [form, probe, selectedMetadataSource, selectedMusicbrainzId]);

  /**
   * R107：歌词逐轨查询参数（TOC 音频轨 + 用户已填/候选已选的曲名/艺术家 + 时长）。
   *
   * 时长按 TOC 帧数换算（1 帧 = 1/75 秒）；元数据候选的时长优先（更接近原始曲目
   * 时长，便于 LRCLIB ±2 s 精确匹配），否则用 TOC 长度。
   */
  const lyricsAudioTracks = useMemo<CdLyricsAudioTrack[]>(() => {
    if (probe === null) return [];
    const selectedTracks = metadata?.selected?.tracks ?? [];
    return probe.toc.tracks
      .filter((track) => track.kind === "audio")
      .map((track) => {
        const selected = selectedTracks.find((row) => row.number === track.number);
        return {
          number: track.number,
          title: form.titles[track.number]?.trim() || (selected?.title ?? ""),
          artist: (selected?.artist ?? "").trim() || form.albumArtist.trim(),
          durationMs:
            typeof selected?.durationMs === "number" && selected.durationMs > 0
              ? selected.durationMs
              : Math.round((track.lengthFrames / 75) * 1000),
        };
      });
  }, [form.albumArtist, form.titles, metadata, probe]);

  /** R107：歌词面板选择变化 → 抓轨请求载荷（null = 不写歌词）。 */
  const { probeGeneration } = discScope;
  const handleLyricsChange = useCallback((lyrics: CdRipLyricsDto | null) => {
    if (mountedRef.current && probeGeneration === discScopeRef.current.probeGeneration) {
      setRipLyrics(lyrics);
    }
  }, [probeGeneration]);

  /** 选中候选 → 抓轨元数据（自动查询后直接用于本次请求，避免 setState 异步时序）。 */
  const ripMetadataFromSelection = useCallback(
    (selected: CdMetadataReleaseDto): CdRipMetadataDto => {
      const tracks: CdRipTrackMetadataDto[] = selected.tracks.map((track) => {
        const item: CdRipTrackMetadataDto = { number: track.number };
        if (track.title !== null && track.title.trim() !== "") item.title = track.title;
        if (track.artist !== null && track.artist.trim() !== "") item.artist = track.artist;
        return item;
      });
      const catalog = normalizeUpcEan(selected.candidate.barcode ?? "") ?? null;
      return {
        album: selected.candidate.title === "" ? null : selected.candidate.title,
        albumArtist: selected.candidate.artist,
        date: selected.candidate.date,
        catalog: catalog === "" ? null : catalog,
        musicbrainzAlbumId:
          selected.candidate.source === "musicBrainz" ? selected.candidate.id : null,
        metadataSource: {
          source: selected.candidate.source,
          id: selected.candidate.id,
          label: metadataSourceLabel(selected.candidate.source),
          url: selected.candidate.sourceUrl,
        },
        tracks,
      };
    },
    [],
  );

  /**
   * R89：抓轨前自动查询（`autoLookupBeforeRip`，默认关）。
   *
   * - 仅当专辑/曲目元数据为空且探测结果存在时触发；
   * - 有界超时（设置值 15s + 500ms 前端兜底）：超时/失败继续抓轨，字段为空/回退 CD-TEXT；
   * - 成功时返回选中候选 → 抓轨元数据；不伪造字段。
   */
  const autoLookupBeforeRip = useCallback(
    async (
      requestProbe: CdProbeDto,
    ): Promise<{ metadata: CdRipMetadataDto | null; coverPath: string | null } | null> => {
      if (metadataSettings?.autoLookupBeforeRip !== true) return null;
      const timeoutMs =
        metadataSettings.autoLookupBeforeRipTimeoutMs > 0
          ? metadataSettings.autoLookupBeforeRipTimeoutMs
          : 15_000;
      const seq = (metadataSeqRef.current += 1);
      const isCurrentLookup = () => mountedRef.current && seq === metadataSeqRef.current;
      setMetadataBusy(true);
      setMetadataError(null);
      let timer: number | null = null;
      try {
        const timeout = new Promise<null>((resolve) => {
          timer = window.setTimeout(() => resolve(null), timeoutMs + 500);
        });
        const lookup = await Promise.race([
          cdLookupMetadata(
            requestProbe.toc,
            fetchCover,
            timeoutMs,
            buildSearchQuery(requestProbe),
          ),
          timeout,
        ]);
        if (!isCurrentLookup()) return null;
        if (lookup === null) {
          toast.push({
            source: "task",
            kind: "warn",
            title: tr("抓轨前自动查询超时（继续抓轨）"),
            message: tr("元数据查询未在 {0}ms 内完成；本次抓轨使用当前字段。", timeoutMs),
          });
          return { metadata: null, coverPath: null };
        }
        setMetadata(lookup);
        applyMetadataSelection(lookup, requestProbe);
        const selected = lookup.selected;
        const cover = lookup.cover;
        return {
          metadata: selected !== null ? ripMetadataFromSelection(selected) : null,
          coverPath: cover?.status === "fetched" ? (cover.cachePath ?? null) : null,
        };
      } catch (error) {
        if (isCurrentLookup()) {
          toast.push({
            source: "task",
            kind: "warn",
            title: tr("抓轨前自动查询失败（继续抓轨）"),
            message: toErrorMessage(error),
          });
        }
        return null;
      } finally {
        if (timer !== null) window.clearTimeout(timer);
        if (isCurrentLookup()) setMetadataBusy(false);
      }
    },
    [
      applyMetadataSelection,
      buildSearchQuery,
      fetchCover,
      metadataSettings,
      ripMetadataFromSelection,
      toast,
    ],
  );

  /**
   * 开始抓轨。
   *
   * `allowConflictPrompt=true`（用户点击）：仅当**本盘正在播放**（`player_status.mediaDrive`
   * 匹配）时才弹窗询问「先停止播放并继续？」；抓取/探测/其它光驱播放占用只提示错误
   * （R60 Major 4：旧实现对所有 `[DRIVE_BUSY]` 都盲目 `player_stop()`，可能误杀无关播放）。
   * 用户确认后由 {@link stopPlaybackAndRetry} 先 `player_stop` 再以 `false` 重试。
   */
  const startRip = useCallback(
    async (allowConflictPrompt = true) => {
      if (!isCurrentDisc() || !canStartCdRipJob(getCdRipJob(cdJobsRef.current, drive))) return;
      setStartError(null);
      if (probe === null || drive === "") {
        setStartError(tr("请先选择光驱并读取曲目"));
        return;
      }
      // R63 cd Major 1：防御静默换盘——探测结果必须属于当前选中光驱，禁止跨盘抓轨。
      if (probe.drive !== drive) {
        setStartError(tr("曲目列表属于其他光驱，请重新读取曲目后再开始抓轨。"));
        return;
      }
      // 后端 probe.diagnostics stage=cyanrip：stock cyanrip 无法按当前 TOC 整盘抓取。
      // 即使按钮在界面上已置灰（或被其它确认弹窗间接调用），也必须在这里硬拦截。
      if (cyanripProbeBlocked) {
        setStartError(cyanripProbeBlockMessage);
        return;
      }
      if (metadataBusy) {
        setStartError(tr("正在查询元数据，请等待完成后再开始抓轨"));
        return;
      }
      if (tools === null) {
        setStartError(
          toolsLoading
            ? tr("正在检查 CD 组件，请稍候再开始抓轨。")
            : tr("CD 组件状态尚未读取，请先点击「重检」。"),
        );
        return;
      }
      if (!toolSummary.ready) {
        setStartError(`[CD_TOOL_MISSING] ${toolSummary.text}`);
        return;
      }
      if (!ripForm.wholeImage && !ripForm.splitTracks) {
        setStartError(tr("至少勾选「整轨 FLAC」或「分轨 FLAC」之一"));
        return;
      }
      if (!isAbsoluteMediaPath(outputDir)) {
        setStartError(tr("输出目录需为完整路径（如 D:\\Music\\CD）"));
        return;
      }
      // R60 Major 6：手动读偏移必须是 [-2000, 2000] 内的整数（NaN/小数/超范围会触发无
      // `[CODE]` 的 serde 反序列化错误）。
      const manualOffset =
        ripForm.offsetMode === "manual" ? parseManualOffset(ripForm.offsetInput) : null;
      if (ripForm.offsetMode === "manual" && manualOffset === null) {
        setStartError(
          tr("手动读偏移需为 {0} 到 {1} 之间的整数（当前为 {2}）", MANUAL_OFFSET_MIN, MANUAL_OFFSET_MAX, JSON.stringify(ripForm.offsetInput)),
        );
        return;
      }
      // R95/R96：读盘重试设置范围校验（与后端 validate 同口径；非法值立即阻止提交）。
      if (
        !Number.isInteger(ripForm.paranoiaLevel) ||
        ripForm.paranoiaLevel < 0 ||
        ripForm.paranoiaLevel > 3
      ) {
        setStartError(tr("paranoid 级别需为 0–3 的整数（3 为最高校验）"));
        return;
      }
      if (
        !Number.isInteger(ripForm.maxRetries) ||
        ripForm.maxRetries < 5 ||
        ripForm.maxRetries > 50
      ) {
        setStartError(tr("paranoia 验证轮次（-r）需为 5–50 的整数（建议 5 的倍数）"));
        return;
      }
      // R96/R225：整轨重复校验次数只接受 0（禁用 -Z、单遍读取）或 2–5；1 非法。
      if (
        !Number.isInteger(ripForm.repeatRips) ||
        (ripForm.repeatRips !== 0 &&
          (ripForm.repeatRips < 2 || ripForm.repeatRips > 5))
      ) {
        setStartError(tr("整轨重复校验次数（-Z）需为 0（单遍读取）或 2–5 的整数"));
        return;
      }
      if (
        !Number.isInteger(ripForm.maxRetryRounds) ||
        ripForm.maxRetryRounds < 0 ||
        ripForm.maxRetryRounds > 2
      ) {
        setStartError(tr("自动重抓轮数需为 0–2 的整数（0 为关闭）"));
        return;
      }
      // R60 Blocking 3：CUE CATALOG 只接受 12/13 位数字 UPC/EAN（12 位自动补 0），提交前与
      // 后端 `normalize_catalog` 同步校验/归一化。
      if (normalizeUpcEan(form.catalog) === null) {
        setStartError(
          tr("[CD_INVALID_METADATA] CUE CATALOG 只接受 12/13 位数字 UPC/EAN；厂牌目录号请留空"),
        );
        return;
      }
      // R99/R104：CTDB 云端纠错必须：CTDB verify 已勾选 + 用户风险确认
      // （localStorage 持久一次性；未确认前仍弹窗，取消则本次不启用）。
      if (ripForm.ctdbRepair) {
        if (!ripForm.ctdb) {
          setStartError(tr("启用云端纠错前必须勾选「CTDB verify」。"));
          return;
        }
        if (!ctdbRepairAckRef.current) {
          setRepairConfirmOpen(true);
          return;
        }
      }
      try {
        window.localStorage.setItem(OUTPUT_DIR_STORAGE_KEY, outputDir.trim());
      } catch {
        // localStorage 不可用不影响抓轨（仅记忆目录失败）。
      }
      dispatchCdJobs({ type: "startRequest", drive, now: Date.now() });
      pendingStartRef.current = discScope;
      let submitted = false;
      try {
        // R89：抓轨前自动查询（默认关；有界超时；失败/超时继续抓轨）。
        let ripMetadata = buildMetadata();
        // R108：Bangumi 应用时显式选择的封面优先（其它来源应用/换盘会清空）。
        let ripCoverPath =
          bangumiCoverPath ??
          (metadata?.cover?.status === "fetched" ? (metadata.cover.cachePath ?? null) : null);
        const metadataEmpty =
          ripMetadata === null ||
          (ripMetadata.album === null &&
            ripMetadata.albumArtist === null &&
            (ripMetadata.tracks === undefined ||
              ripMetadata.tracks.every((track) => track.title === undefined)));
        if (metadataEmpty && metadataSettings?.autoLookupBeforeRip === true) {
          const auto = await autoLookupBeforeRip(probe);
          if (auto !== null) {
            if (auto.metadata !== null) ripMetadata = auto.metadata;
            if (auto.coverPath !== null) ripCoverPath = auto.coverPath;
          }
        }
        if (!isCurrentDisc()) return;
        pendingStartRef.current = null;
        // 自动查询期间可能已经收到该盘的外部抓轨任务。
        if (isCdRipJobRunning(getCdRipJob(cdJobsRef.current, drive))) {
          dispatchCdJobs({ type: "startFailed", drive, error: null, now: Date.now() });
          return;
        }
        submitted = true;
        const started = await cdRipStart({
          drive,
          outputDir: outputDir.trim(),
          wholeImage: ripForm.wholeImage,
          splitTracks: ripForm.splitTracks,
          keepHtoa: ripForm.keepHtoa,
          flacLevel: ripForm.flacLevel,
          parallelJobs: 2,
          offsetOverride: manualOffset,
          accurateRip: ripForm.accurateRip,
          // R95/R96：读盘重试设置（UI 可调；后端会再校验范围）。
          paranoiaLevel: ripForm.paranoiaLevel,
          maxRetries: ripForm.maxRetries,
          repeatRips: ripForm.repeatRips,
          maxRetryRounds: ripForm.maxRetryRounds,
          ctdb: ripForm.ctdb,
          ctdbRepair: ripForm.ctdbRepair
            ? { enabled: true, confirmed: true, allowLowConfidence: false }
            : null,
          coverPath: ripCoverPath,
          metadata: ripMetadata,
          // R107：歌词选择（设置关闭/未选择时为 null；后端忽略并 warning）。
          lyrics: ripLyrics,
          // R128：抓轨/verify/repair 完成后生成 SHA256SUMS.txt（默认开；可关闭）。
          generateSha256Manifest: ripForm.generateSha256Manifest,
        });
        if (!mountedRef.current) return;
        dispatchCdJobs({
          type: "started",
          drive,
          jobId: started.jobId,
          startedAt: started.startedAt,
          now: Date.now(),
        });
        if (isCurrentDisc()) {
          setDriveConflict(null);
          setRepairConfirmOpen(false);
        }
        // 用状态快照补齐监听尚未收到的进度或结果。
        void syncJobStatus();
      } catch (error) {
        if (!mountedRef.current || (!submitted && !isCurrentDisc())) return;
        if (!submitted) pendingStartRef.current = null;
        const raw = toErrorMessage(error);
        // R60 Major 4：区分占用者——只有「本盘正在播放」才弹「先停止播放并继续」；
        // 抓取/探测占用（或其它光驱的播放）只提示，不得误杀无关 mpv。
        if (isCurrentDisc() && allowConflictPrompt && cdErrorCode(raw) === "DRIVE_BUSY") {
          try {
            const status = await playerStatus();
            if (!mountedRef.current) return;
            if (
              status.running &&
              status.mediaDrive === drive &&
              isCurrentDisc() &&
              !isCdRipJobRunning(getCdRipJob(cdJobsRef.current, drive))
            ) {
              dispatchCdJobs({ type: "startFailed", drive, error: null, now: Date.now() });
              setDriveConflict({ message: raw, drive });
              return;
            }
          } catch {
            if (!mountedRef.current) return;
          }
        }
        const current = isCurrentDisc();
        dispatchCdJobs({ type: "startFailed", drive, error: current ? raw : null, now: Date.now() });
        if (current && !isCdRipJobRunning(getCdRipJob(cdJobsRef.current, drive))) {
          setStartError(raw);
        }
      }
    },
    [
      autoLookupBeforeRip,
      bangumiCoverPath,
      buildMetadata,
      cyanripProbeBlockMessage,
      cyanripProbeBlocked,
      discScope,
      dispatchCdJobs,
      drive,
      form.catalog,
      isCurrentDisc,
      metadata,
      metadataBusy,
      metadataSettings?.autoLookupBeforeRip,
      outputDir,
      probe,
      ripForm,
      ripLyrics,
      syncJobStatus,
      toolSummary,
      tools,
      toolsLoading,
    ],
  );

  /** 冲突弹窗确认：先停止播放（释放播放设备租约），再重试抓轨。 */
  const stopPlaybackAndRetry = useCallback(async () => {
    if (driveConflict === null || !isCurrentDisc()) return;
    setStopPlaybackBusy(true);
    setStartError(null);
    try {
      await playerStop();
      if (!isCurrentDisc()) return;
      toast.push({
        source: "task",
        kind: "info",
        title: tr("播放已停止"),
        message: tr("正在重试抓轨…"),
      });
      setDriveConflict(null);
      await startRip(false);
    } catch (error) {
      if (isCurrentDisc()) {
        setStartError(toErrorMessage(error));
        setDriveConflict(null);
      }
    } finally {
      if (isCurrentDisc()) setStopPlaybackBusy(false);
    }
  }, [driveConflict, isCurrentDisc, startRip, toast]);

  // R60 Nit 13：冲突弹窗可访问性——打开时聚焦弹窗、关闭时归还焦点。
  useEffect(() => {
    if (driveConflict === null) return;
    conflictReturnFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    conflictDialogRef.current?.focus();
    return () => {
      conflictReturnFocusRef.current?.focus();
      conflictReturnFocusRef.current = null;
    };
  }, [driveConflict]);

  // R60 Nit 13：Escape 关闭冲突弹窗（处理中时忽略，避免中途取消 player_stop 流程）。
  useEffect(() => {
    if (driveConflict === null) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !stopPlaybackBusy) {
        setDriveConflict(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [driveConflict, stopPlaybackBusy]);

  const cancelRip = useCallback(async () => {
    if (!isCurrentDisc()) return;
    const current = getCdRipJob(cdJobsRef.current, driveRef.current);
    if (!isCdRipJobRunning(current) || current.cancelBusy) return;
    const { drive: jobDrive, jobId } = current;
    dispatchCdJobs({ type: "cancelBusy", drive: jobDrive, jobId, busy: true });
    setStartError(null);
    try {
      await cdRipCancel(jobId, jobDrive);
    } catch (error) {
      const selected = getCdRipJob(cdJobsRef.current, driveRef.current);
      if (
        isCurrentDisc() &&
        selected.key === current.key &&
        isCdRipJobRunning(selected) &&
        selected.jobId === jobId
      ) {
        setStartError(toErrorMessage(error));
      }
    } finally {
      if (mountedRef.current) {
        dispatchCdJobs({ type: "cancelBusy", drive: jobDrive, jobId, busy: false });
      }
    }
  }, [dispatchCdJobs, isCurrentDisc]);

  /**
   * 「清空结果」：只清理**任务展示态**（结果/错误/进度），保留探测、元数据、封面与表单。
   *
   * R63 cd Minor 7：旧实现会清 metadata/selectedRelease 却保留 form 文本（静默丢封面与
   * 已选 MB release），还会在元数据请求在途时制造竞态；现在仅在无任务运行时可用。
   */
  const resetForNextDisc = useCallback(() => {
    const currentDrive = driveRef.current;
    if (!canStartCdRipJob(getCdRipJob(cdJobsRef.current, currentDrive))) return;
    dispatchCdJobs({ type: "clear", drive: currentDrive, now: Date.now() });
    setStartError(null);
  }, [dispatchCdJobs]);

  // ─── 计算禁用原因（无障碍提示 + title）────────────────────────────────
  const startBlockReason = useMemo(() => {
    // tools 未加载完成时不能当成「缺组件」：先明确「检查中」，只有后端给出 missing 才提示安装。
    if (toolsLoading) return tr("正在检查 CD 组件，请稍候…");
    if (!toolSummary.ready) return toolSummary.text;
    if (probe === null) return tr("请选择光驱并读取曲目。");
    // R63 cd Major 1：探测结果与当前光驱不一致时必须重新探测（防跨盘抓轨）。
    if (probe.drive !== drive) {
      return tr("曲目列表属于其他光驱，请重新读取曲目。");
    }
    if (cyanripProbeBlocked) {
      return tr("末条音轨超出 cyanrip 整盘读取范围，已阻止抓轨；仍可读取曲目、查询专辑信息及校准较早音轨。");
    }
    if (metadataBusy) return tr("正在查询元数据，请等待完成后再开始抓轨。");
    if (selfTestBusy) return tr("光驱正在自检，请稍候。");
    if (calibrationBusy) return tr("正在校准光驱，请稍候。");
    if (running) return tr("抓轨进行中，完成或取消后才能开始新任务。");
    // R78：同盘被播放/其它抓取/探测占用时置灰并提示（不同光驱可并行）。
    if (selectedLease !== undefined) {
      return tr("光驱 {0} 正被「{1}」占用，请稍后重试。", formatDriveBadge(drive), selectedLease.kindLabel);
    }
    if (!ripForm.wholeImage && !ripForm.splitTracks) return tr("至少勾选「整轨」或「分轨」。");
    if (!isAbsoluteMediaPath(outputDir)) return tr("请选择文件夹，或输入完整路径。");
    if (
      ripForm.offsetMode === "manual" &&
      parseManualOffset(ripForm.offsetInput) === null
    ) {
      return tr("手动读偏移需为 {0} 到 {1} 之间的整数。", MANUAL_OFFSET_MIN, MANUAL_OFFSET_MAX);
    }
    if (normalizeUpcEan(form.catalog) === null) {
      return tr("CUE CATALOG 只接受 12/13 位数字 UPC/EAN（厂牌目录号请留空）。");
    }
    return null;
  }, [uiLanguage(),
    form.catalog,
    calibrationBusy,
    selfTestBusy,
    cyanripProbeBlocked,
    metadataBusy,
    outputDir,
    probe,
    ripForm.offsetInput,
    ripForm.offsetMode,
    ripForm.splitTracks,
    ripForm.wholeImage,
    running,
    selectedLease,
    drive,
    toolSummary,
    toolsLoading,
  ]);

  const probeHint =
    probeError === null ? null : (describeCdError(probeError) ?? describeDriveLeaseError(probeError));
  const startHint =
    startError === null ? null : (describeCdError(startError) ?? describeDriveLeaseError(startError));
  const jobHint = jobError === null ? null : describeCdError(jobError);
  const currentPhase = cdJob.phase ?? "probing";
  const currentPercent = cdJob.percent;
  useEffect(() => setCheckJobError(null), [jobId, drive]);

  // ─── R133：抓取速度统计（x / MB/s / 已用 / 剩余；CD 1x = 176,400 B/s）──────
  /** TOC 音频总帧（事件 `framesTotal` 缺失时的兜底；audio 轨帧数之和）。 */
  const cdTocAudioFrames = useMemo(() => {
    if (probe === null) return null;
    let frames = 0;
    for (const track of probe.toc.tracks) {
      if (track.kind !== "audio") continue;
      frames += Math.max(0, track.lengthFrames);
    }
    return frames > 0 ? frames : null;
  }, [probe]);
  const cdStartedAtMs = cdJob.startedAtMs;
  /** 终态总耗时：优先采用结果的 elapsedMs，其次采用后端的起止时间。 */
  const cdTerminalElapsedMs = (() => {
    if (!cdTerminal) return null;
    if (result !== null && Number.isFinite(result.elapsedMs)) return result.elapsedMs;
    const finishedAtMs =
      parseRipStartedAtMs(lastJob?.finishedAt) ?? parseRipStartedAtMs(cdJob.terminal?.at);
    return cdStartedAtMs === null || finishedAtMs === null
      ? null
      : Math.max(0, finishedAtMs - cdStartedAtMs);
  })();
  const globalTask = useOptionalGlobalTaskMonitor()?.activeRips.find(
    (item) => item.kind === "cdRip" && item.jobId === jobId,
  );
  const cdRate = useRipRate({
    jobId: globalTask && !cdTerminal ? null : jobId,
    mediaKind: "cd",
    phase: currentPhase,
    terminal: cdTerminal,
    startedAtMs: cdTerminal ? null : cdStartedAtMs,
    percent: currentPercent,
    round: progress?.round ?? null,
    framesRead: progress?.framesRead ?? null,
    framesTotal: progress?.framesTotal ?? cdTocAudioFrames,
    totalBytes:
      cdTocAudioFrames === null ? null : cdTocAudioFrames * CD_AUDIO_FRAME_BYTES,
    terminalElapsedMs: cdTerminalElapsedMs,
    stalled: (progress?.stallSeconds ?? 0) > 0,
  });

  const canShowIntro = fixedDrive !== undefined && !running && !cdTerminal &&
    !startBusy && !repairConfirmOpen && !jobError && !startError && !listenError && !drivesError;
  const intro = canShowIntro && !workspaceOpen;
  const readTracks = (
    <button
      type="button"
      className={probe === null ? "btn primary" : "btn ghost"}
      onClick={() => void probeDisc()}
      disabled={
        probeBusy ||
        calibrationBusy ||
        selfTestBusy ||
        metadataBusy ||
        running ||
        startBusy ||
        stopPlaybackBusy ||
        drive === "" ||
        selectedLease !== undefined
      }
      title={
        selectedLease !== undefined
          ? tr("光驱 {0} 正被「{1}」占用", formatDriveBadge(drive), selectedLease.kindLabel)
          : tr("从音乐 CD 读取曲目和专辑信息")
      }
    >
      {intro && !probeBusy && <MediaIcon kind="save" />}
      {!intro && !probeBusy && probe && <MediaIcon kind="refresh" small />}
      {probeBusy ? tr("正在读取曲目…") : probe !== null ? tr("重新读取曲目") : intro ? tr("保存音乐…") : tr("读取曲目")}
    </button>
  );

  return (
    <div className="bs-fit-page" aria-label={tr("CD 抓轨工作区")}>
      {intro && (
        <div className="bs-fit-pane bs-pane-scroll media-start-pane">
          <MediaStart title={drive ? tr("音乐 CD") : tr("请连接光驱")}
            hint={!drive ? tr("连接后点击「来源」旁的刷新按钮。")
              : probe ? tocSummary(probe.toc)
              : selectedLease ? tr("光驱正在{0}，请稍后再试。", selectedLease.kindLabel)
              : tr("查看曲目并选择专辑的保存位置。")}
            more={drive && !probe && <button type="button" onClick={() => setWorkspaceOpen(true)}>{tr("更多设置")}</button>}>
            {probe ? (
              <button type="button" className="btn primary" onClick={() => setWorkspaceOpen(true)}>
                {tr("查看曲目")}
              </button>
            ) : drive && readTracks}
            {drive && toolsMissing && onGoToDeps && (
              <button type="button" className="btn" onClick={onGoToDeps}>{tr("安装 CD 组件")}</button>
            )}
          </MediaStart>
          {toolsError && <ErrorNote title={tr("无法检查 CD 组件")} message={toolsError} hint={describeCdError(toolsError)} />}
          {probeError && <ErrorNote title={tr("无法读取曲目")} message={probeError} hint={probeHint} onDismiss={() => setProbeError(null)} />}
        </div>
      )}
      {/* ─── 固定顶部命令台：读取曲目 + 输出目录 + 开始抓轨 + 抓轨参数抽屉 ─── */}
      <section hidden={intro} className="bs-command-deck cd-controls" aria-label={tr("CD 抓轨控制栏")}>
        <div className="bs-command-row">
          {fixedDrive === undefined ? (
            <div className="bs-inline-drives" role="group" aria-label={tr("CD 光驱选择")}>
              {drives.length === 0 && <span className="muted">{tr("未检测到 CD 光驱")}</span>}
              {drives.map((item) => {
                const active = item.drive === drive;
                const lease = leasesByDrive.get(item.drive);
                return (
                  <button
                    key={item.drive}
                    type="button"
                    className={active ? "drive-chip selected" : "drive-chip"}
                    aria-pressed={active}
                    onClick={() => setSelectedDrive(item.drive)}
                    disabled={probeBusy || metadataBusy || running || startBusy || stopPlaybackBusy}
                  >
                    <span className="drive-letter">{formatDriveBadge(item.drive)}</span>
                    <span className="drive-label">{item.label ?? tr("无卷标")}</span>
                    {lease !== undefined && (
                      <span className="badge warn">{tr("正在{0}", lease.kindLabel)}</span>
                    )}
                  </button>
                );
              })}
              <button
                type="button"
                className="btn small ghost"
                onClick={() => void refreshDrives()}
                disabled={probeBusy || metadataBusy || running || startBusy || stopPlaybackBusy}
              >
                {tr("刷新光驱")}
              </button>
            </div>
          ) : (
            <div className="bs-disc-summary-tags">
              <h1>{running ? tr("正在抓轨") : probe || cdTerminal ? tr("保存音乐") : tr("音乐 CD")}</h1>
              {probe !== null && (
                <span className="muted">
                  {tocSummary(probe.toc)}
                  {probe.multiSession ? tr(" · 多区段") : ""}
                </span>
              )}
              {leases.length > 1 && (
                <span className="muted">
                  {tr("并行任务 · {0}", leases.map((l) => `${formatDriveBadge(l.drive)}${l.kindLabel}`).join(" · "))}
                </span>
              )}
            </div>
          )}

          <div className="bs-command-actions">
            {canShowIntro && !intro && (
              <button type="button" className="btn ghost" disabled={probeBusy}
                onClick={() => setWorkspaceOpen(false)}><MediaIcon kind="back" small />{tr("返回")}</button>
            )}
            <span
              className={`badge ${
                toolSummary.ready ? "ok" : toolsLoading ? "neutral" : toolsMissing ? "warn" : "neutral"
              }`}
              hidden={toolSummary.ready}
              title={
                tools !== null
                  ? toolSummary.ready
                    ? tr("CD 抓轨组件与偏移表已就绪")
                    : toolSummary.text
                  : toolsLoading
                    ? tr("正在检查 CD 组件与偏移表…")
                    : toolsError !== null
                      ? tr("CD 工具状态检查失败：{0}", toolsError)
                      : tr("尚未读取 CD 工具状态")
              }
            >
              {toolSummary.ready
                ? tr("CD 组件就绪")
                : toolsLoading
                  ? tr("正在检查 CD 组件…")
                  : toolsMissing
                    ? tr("缺 CD 组件")
                    : tr("CD 组件状态未知")}
            </span>
            {!toolSummary.ready && (
              <>
                {toolsMissing && onGoToDeps !== undefined && (
                  <button type="button" className="btn small primary" onClick={onGoToDeps}>
                    {tr("去安装组件")}
                  </button>
                )}
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => void refreshTools()}
                  disabled={toolsChecking}
                >
                  {toolsChecking ? tr("检查中…") : tr("重检")}
                </button>
              </>
            )}
            {!intro && !running && readTracks}
            {(running || cdTerminal || showRipParams) && (
              <button type="button" className="btn ghost drive-refresh" onClick={() => void syncJobStatus(true)}
                disabled={checkingJob} aria-busy={checkingJob} title={tr("刷新抓轨任务状态")}>
                <MediaIcon kind="refresh" small />{tr("刷新状态")}
              </button>
            )}
            {running && (
              <button type="button" className="btn danger" onClick={() => void cancelRip()} disabled={cancelBusy}>
                {cancelBusy ? tr("取消中…") : tr("取消保存")}
              </button>
            )}
            {cdTerminal && (
              <button type="button" className="btn ghost" onClick={resetForNextDisc} disabled={!canStartRip}>
                {tr("清空结果")}
              </button>
            )}
          </div>
        </div>
        {jobId !== null && (
          <CdRipProgress job={cdJob} rate={cdRate} elapsed={globalTask?.rateStats.elapsedSeconds} />
        )}
        {checkJobError && <ErrorNote title={tr("无法刷新任务状态")} message={checkJobError} onDismiss={() => setCheckJobError(null)} />}
        {probe && !running && !cdTerminal && !probeBusy && <ExistingCaptureHint query={{ kind: "cd", toc: probe.toc }} />}
        <div className="bs-command-row" hidden={running}>
          <input
            className="bs-text-input bs-output-input"
            type="text"
            value={outputDir}
            onChange={(event) => setOutputDir(event.target.value)}
            onBlur={persistOutputDir}
            placeholder={tr("选择文件夹，自动创建专辑目录")}
            disabled={running}
            spellCheck={false}
            aria-label={tr("保存音乐的位置")}
            title={tr("自动填入上次使用的文件夹")}
          />
          <button
            type="button"
            className="btn small"
            onClick={() => void pickOutputDir()}
            disabled={running}
            title={tr("选择保存音乐的文件夹")}
          >
            {tr("选择文件夹")}
          </button>

          <div className="bs-command-actions">
            <button
              type="button"
              className="btn primary"
              onClick={() => void startRip()}
              disabled={!canStartRip || startBlockReason !== null}
              title={startBlockReason ?? tr("开始抓轨")}
            >
              {startBusy ? tr("启动中…") : tr("保存音乐")}
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={() => setShowRipParams((prev) => !prev)}
              aria-expanded={showRipParams}
            >
              {tr("更多选项")} <MediaIcon kind="more" small />
            </button>
          </div>
        </div>

        {/* 按需展开的抓轨编码与纠错参数面板 */}
        {!running && showRipParams && (
          <div className="bs-adv-drawer" role="region" aria-label={tr("CD 抓轨与校验参数")}>
            <div className="cd-settings-grid" style={{ width: "100%" }}>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.wholeImage}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, wholeImage: event.target.checked }))
                  }
                  disabled={running}
                />
                {tr("整轨 FLAC + 外部 CUE（内嵌 CUESHEET 与封面）")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.splitTracks}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, splitTracks: event.target.checked }))
                  }
                  disabled={running}
                />
                {tr("分轨 FLAC（无损切分）")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.keepHtoa}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, keepHtoa: event.target.checked }))
                  }
                  disabled={running}
                />
                {tr("保留 HTOA（导出 00 - HTOA.flac）")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.generateSha256Manifest}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      generateSha256Manifest: event.target.checked,
                    }))
                  }
                  disabled={running}
                />
                {tr("校验通过后生成 SHA256SUMS.txt")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.accurateRip}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, accurateRip: event.target.checked }))
                  }
                  disabled={running}
                />
                {tr("AccurateRip 在线校验")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.ctdb}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, ctdb: event.target.checked }))
                  }
                  disabled={running}
                />
                {tr("CTDB verify 校验")}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={ripForm.ctdbRepair}
                  onChange={(event) =>
                    setRipForm((current) => ({ ...current, ctdbRepair: event.target.checked }))
                  }
                  disabled={running || !ripForm.ctdb}
                />
                {tr("CTDB 云端纠错（首次需确认）")}
              </label>
              {ripForm.ctdbRepair && ctdbRepairAcknowledged && (
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={resetCtdbRepairAcknowledged}
                >
                  {tr("重置云端纠错确认")}
                </button>
              )}

              <label className="cd-field">
                <span className="cd-field-label">{tr("FLAC 压缩级别")}</span>
                <select
                  className="cd-select"
                  value={ripForm.flacLevel}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      flacLevel: Number(event.target.value),
                    }))
                  }
                  disabled={running}
                >
                  {Array.from({ length: 9 }, (_, level) => (
                    <option key={level} value={level}>
                      -{level}
                      {level === 5 ? tr("（默认）") : ""}
                    </option>
                  ))}
                </select>
              </label>

              <label className="cd-field">
                <span className="cd-field-label">{tr("paranoid 级别 (-P)")}</span>
                <select
                  className="cd-select"
                  value={ripForm.paranoiaLevel}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      paranoiaLevel: Number(event.target.value),
                    }))
                  }
                  disabled={running}
                >
                  {[0, 1, 2, 3].map((level) => (
                    <option key={level} value={level}>
                      {level}
                      {level === 3 ? tr("（默认最高）") : ""}
                    </option>
                  ))}
                </select>
              </label>

              <label className="cd-field">
                <span className="cd-field-label">{tr("验证轮次 (-r)")}</span>
                <select
                  className="cd-select"
                  value={ripForm.maxRetries}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      maxRetries: Number(event.target.value),
                    }))
                  }
                  disabled={running}
                >
                  {[5, 10, 20, 30, 40, 50].map((count) => (
                    <option key={count} value={count}>
                      {count}
                      {count === 10 ? tr("（默认）") : ""}
                    </option>
                  ))}
                </select>
              </label>

              <label className="cd-field">
                <span className="cd-field-label">{tr("重复抓轨一致 (-Z)")}</span>
                <select
                  className="cd-select"
                  value={ripForm.repeatRips}
                  title={tr("0 为单遍读取（适合不支持多遍重读的 USB 光驱）；2–5 为连续多次校验一致后才采用")}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      repeatRips: Number(event.target.value),
                    }))
                  }
                  disabled={running}
                >
                  {[0, 2, 3, 4, 5].map((count) => (
                    <option key={count} value={count}>
                      {count === 0 ? tr("关闭（单遍读取）") : tr("{0} 次一致", count)}
                    </option>
                  ))}
                </select>
              </label>

              <label className="cd-field">
                <span className="cd-field-label">{tr("坏道自动重抓")}</span>
                <select
                  className="cd-select"
                  value={ripForm.maxRetryRounds}
                  onChange={(event) =>
                    setRipForm((current) => ({
                      ...current,
                      maxRetryRounds: Number(event.target.value),
                    }))
                  }
                  disabled={running}
                >
                  {[0, 1, 2].map((rounds) => (
                    <option key={rounds} value={rounds}>
                      {rounds === 0 ? tr("关闭") : tr("{0} 轮", rounds)}
                    </option>
                  ))}
                </select>
              </label>

              <fieldset className="cd-offset">
                <legend>{tr("读偏移模式")}</legend>
                <label className="check-row">
                  <input
                    type="radio"
                    name={`cd-offset-mode-${drive || "default"}`}
                    checked={ripForm.offsetMode === "auto"}
                    onChange={() =>
                      setRipForm((current) => ({ ...current, offsetMode: "auto" }))
                    }
                    disabled={running}
                  />
                  {tr("自动匹配官方偏移或已验证的校准记录")}
                </label>
                <label className="check-row">
                  <input
                    type="radio"
                    name={`cd-offset-mode-${drive || "default"}`}
                    checked={ripForm.offsetMode === "manual"}
                    onChange={() =>
                      setRipForm((current) => ({ ...current, offsetMode: "manual" }))
                    }
                    disabled={running}
                  />
                  {tr("手动覆盖（仅本次抓轨；")}{MANUAL_OFFSET_MIN}..{MANUAL_OFFSET_MAX}）
                  <input
                    className="cd-input cd-offset-input"
                    type="text"
                    inputMode="numeric"
                    value={ripForm.offsetInput}
                    onChange={(event) =>
                      setRipForm((current) => ({
                        ...current,
                        offsetInput: event.target.value,
                      }))
                    }
                    disabled={running || ripForm.offsetMode !== "manual"}
                    aria-label={tr("手动读偏移（samples）")}
                    aria-invalid={
                      ripForm.offsetMode === "manual" &&
                      parseManualOffset(ripForm.offsetInput) === null
                    }
                    spellCheck={false}
                  />
                </label>
                <p className="muted" style={{ margin: "4px 0 0" }}>
                  {canUseCdCalibration
                    ? tr("手动覆盖只影响本次抓轨。持久校准可在「校准详情」中管理。")
                    : tr("手动覆盖仅对本次生效；持久校准仅桌面端可用。")}
                </p>
              </fieldset>
            </div>
          </div>
        )}

        {!running && startBlockReason !== null && probe !== null && (outputDir.trim() || selectedLease || cyanripProbeBlocked || toolsMissing) && (
          <div className="bs-inline-hint" role="note">
            {startBlockReason}
          </div>
        )}

        {/* R104：实验性 CTDB 云端纠错首次风险确认 */}
        {repairConfirmOpen && (
          <section className="card state-card warn" aria-label={tr("CTDB 云端纠错风险确认")}>
            <div className="card-head">
              <h2 className="card-title">{tr("启用 CTDB 云端纠错？")}</h2>
              <span className="badge warn">{tr("实验功能")}</span>
            </div>
            <p className="muted" style={{ margin: "0 0 8px" }}>
              {tr("CTDB 校验发现坏采样时，会从云端下载校验数据尝试修复；复核不通过将自动回滚原始数据。确认后本机将记住此选择。")}
            </p>
            <div className="actions">
              <button
                type="button"
                className="btn primary"
                onClick={() => {
                  if (!isCurrentDisc()) return;
                  acknowledgeCtdbRepair();
                  setRepairConfirmOpen(false);
                  void startRip(false);
                }}
              >
                {tr("确认并记住，开始抓轨")}
              </button>
              <button
                type="button"
                className="btn ghost"
                onClick={() => {
                  setRepairConfirmOpen(false);
                  setRipForm((current) => ({ ...current, ctdbRepair: false }));
                  toast.push({
                    source: "user",
                    kind: "info",
                    title: tr("已取消 CTDB 云端纠错"),
                    message: tr("本次已关闭云端纠错开关；如需启用可在抓轨参数中重新勾选。"),
                  });
                }}
              >
                {tr("取消（本次不启用）")}
              </button>
            </div>
          </section>
        )}

        {toolsError !== null && (
          <ErrorNote title={tr("工具状态检查失败")} message={toolsError} hint={describeCdError(toolsError)} />
        )}
        {drivesError !== null && <ErrorNote title={tr("获取光驱列表失败")} message={drivesError} />}
        {probeError !== null && (
          <ErrorNote
            title={tr("无法读取曲目")}
            message={probeError}
            hint={probeHint}
            onDismiss={() => setProbeError(null)}
          />
        )}
        {startError !== null && (
          <ErrorNote
            title={tr("无法开始抓轨")}
            message={startError}
            hint={startHint}
            onDismiss={() => {
              setStartError(null);
              dispatchCdJobs({ type: "clearError", drive: driveRef.current });
            }}
          />
        )}
        {cyanripProbeBlocked && (
          <ErrorNote
            title={tr("整盘抓取不可用（末轨超出读取边界）")}
            message={cyanripProbeBlockMessage}
            hint={tr("已阻止开始抓轨；读取曲目、查询专辑信息与较早音轨校准仍可用。")}
          />
        )}
        {listenError !== null && (
          <ErrorNote title={tr("无法监听进度事件")} message={listenError} />
        )}
      </section>

      {!!drive && (canUseCdCalibration ? (
        <CdAutoCalibrationCard key={drive + "-" + (mediaRevision ?? 0)} drive={drive} probe={probe}
          hidden={running} disabled={running || startBusy || probeBusy || !!selfTestBusy || selectedLease !== undefined}
          manualOffsetActive={ripForm.offsetMode === "manual"}
          manualOffsetText={ripForm.offsetInput}
          onBusyChange={setCalibrationBusy}
          onChanged={() => void refreshTools()}
        />
      ) : !running && probe && (
        <p className="cd-calibration-host muted" role="note">
          {tr("读偏移校准仅在桌面端可用。仍可使用官方偏移表或在更多选项中手动指定偏移。")}
        </p>
      ))}

      {/* 曲目和歌词。进度固定在曲目之前，长专辑也能立即看到当前步骤。 */}
      <div className="bs-fit-split" hidden={intro || (running && !probe)}>
        <section className="bs-fit-pane bs-pane-scroll" aria-label={tr("音轨与歌词")}>
          {probe !== null && (
            <>
              {probeFromCache && (
                <div className="hint-line" role="note">
                  {tr("上次读取于 {0}。换盘后请重新读取曲目。", formatTime(probeAt ?? new Date(0)))}
                </div>
              )}

              {running && (form.album || form.albumArtist || form.date || form.catalog || metadata?.cover?.dataUrl) && (
                <div className="cd-rip-album">
                  {metadata?.cover?.dataUrl && <img src={metadata.cover.dataUrl} width={44} height={44} alt={tr("专辑封面")} />}
                  {form.album && <strong>{form.album}</strong>}
                  {form.albumArtist && <span>{form.albumArtist}</span>}
                  {form.date && <span>{form.date}</span>}
                  {form.catalog && <span className="mono">{form.catalog}</span>}
                </div>
              )}
              <div className="card cd-album-edit" hidden={running}>
                <div className="bs-cd-album-header">
                  {(metadata?.cover?.dataUrl || bangumiCoverPath) && <div className="bs-cd-cover-box">
                    {metadata?.cover?.dataUrl !== null && metadata?.cover?.dataUrl !== undefined ? (
                      <img
                        className="cd-cover"
                        src={metadata.cover.dataUrl}
                        alt={tr("封面预览")}
                        width={96}
                        height={96}
                      />
                    ) : (
                      <div className="cd-cover cd-cover-empty" aria-hidden="true">
                        {bangumiCoverPath !== null ? tr("BGM 封面") : tr("无封面")}
                      </div>
                    )}
                  </div>}

                  <div className="bs-cd-album-fields">
                    <label className="cd-field">
                      <span className="cd-field-label">{tr("专辑标题")}</span>
                      <input
                        className="cd-input"
                        type="text"
                        value={form.album}
                        onChange={(event) =>
                          updateFormField((current) => ({ ...current, album: event.target.value }))
                        }
                        placeholder={tr("选填")}
                        disabled={running}
                      />
                    </label>
                    <label className="cd-field">
                      <span className="cd-field-label">{tr("专辑艺术家")}</span>
                      <input
                        className="cd-input"
                        type="text"
                        value={form.albumArtist}
                        onChange={(event) =>
                          updateFormField((current) => ({
                            ...current,
                            albumArtist: event.target.value,
                          }))
                        }
                        placeholder={tr("选填")}
                        disabled={running}
                      />
                    </label>
                    {(showRipParams || form.date || form.catalog) && <>
                      <label className="cd-field">
                        <span className="cd-field-label">{tr("发行日期")}</span>
                        <input
                          className="cd-input"
                          type="text"
                          value={form.date}
                          onChange={(event) =>
                            updateFormField((current) => ({ ...current, date: event.target.value }))
                          }
                          placeholder={tr("如 2024 或 2024-01-01")}
                          disabled={running}
                        />
                      </label>
                      <label className="cd-field">
                        <span className="cd-field-label">{tr("UPC/EAN（12/13 位数字）")}</span>
                        <input
                          className="cd-input"
                          type="text"
                          inputMode="numeric"
                          value={form.catalog}
                          onChange={(event) =>
                            updateFormField((current) => ({
                              ...current,
                              catalog: event.target.value,
                            }))
                          }
                          placeholder={tr("输入 12 或 13 位条形码")}
                          disabled={running}
                          spellCheck={false}
                          aria-invalid={normalizeUpcEan(form.catalog) === null}
                        />
                      </label>
                    </>}
                  </div>
                </div>

                {normalizeUpcEan(form.catalog) === null && (
                  <div className="hint-line" role="alert" style={{ marginTop: 8 }}>
                    {tr("CATALOG 只接受 12/13 位数字 UPC/EAN；请清空或改为纯数字。")}
                  </div>
                )}

                {bangumiCoverPath !== null && (
                  <div className="muted mono" style={{ marginTop: 6 }}>
                    {tr("已选 Bangumi 封面 · {0}", bangumiCoverPath)}
                  </div>
                )}

                <div className="bs-disc-summary-tags" hidden={!showRipParams && !probe.htoaCandidateFrames && !probe.cdText} style={{ marginTop: 10 }}>
                  {showRipParams && probe.identity !== null && (
                    <span className="muted">
                      {probe.identity.model}（{probe.identity.busType ?? "?"} ·{" "}
                      {probe.identity.revision ?? "?"}）
                    </span>
                  )}
                  {probe.htoaCandidateFrames !== null && (
                    <span className="badge warn">{tr("可能有 HTOA · {0} 帧", probe.htoaCandidateFrames)}</span>
                  )}
                  {probe.cdText !== null && (
                    <span className="muted">
                      CD-TEXT: {probe.cdText.title ?? tr("无标题")}
                      {probe.cdText.performer !== null ? ` / ${probe.cdText.performer}` : ""}
                    </span>
                  )}
                </div>

                {/* 光盘标识（CDDB/MB/AR DiscID HEX）默认折叠：核对 CUE REM / 日志排查时才需要。 */}
                <details className="cd-diagnostics" hidden={!showRipParams} style={{ marginTop: 8 }}>
                  <summary>{tr("光盘标识")}</summary>
                  <div className="mono muted" style={{ marginTop: 6 }}>
                    CDDB {formatDiscIdHex(probe.discIds.cddbId)} · MB{" "}
                    {probe.discIds.mbDiscid ?? "—"} · AR {formatDiscIdHex(probe.discIds.arId1)}/
                    {formatDiscIdHex(probe.discIds.arId2)}
                  </div>
                </details>

                {otherProbeDiagnostics.length > 0 && (
                  <details className="cd-diagnostics" style={{ marginTop: 8 }}>
                    <summary>{tr("其他 TOC 诊断（{0}）", otherProbeDiagnostics.length)}</summary>
                    <ul className="notes">
                      {otherProbeDiagnostics.map((diagnostic, index) => (
                        <li key={`${diagnostic.stage}-${index}`}>
                          [{diagnostic.stage}] {diagnostic.message}
                        </li>
                      ))}
                    </ul>
                  </details>
                )}
              </div>

              <div className="cd-table-wrap">
                <table className="cd-table">
                  <thead>
                    <tr>
                      <th scope="col">{tr("轨")}</th>
                      {(showRipParams || probe.toc.dataTrackCount > 0) && <th scope="col">{tr("类型")}</th>}
                      <th scope="col">{tr("曲名")}</th>
                      {showRipParams && <>
                        <th scope="col">{tr("起始位置")}</th>
                        <th scope="col">{tr("前间隙")}</th>
                      </>}
                      <th scope="col">{tr("时长")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {probe.toc.tracks.map((track) => (
                      <tr key={track.number}
                        aria-current={running && progress?.track === track.number ? "true" : undefined}>
                        <td className="mono">{String(track.number).padStart(2, "0")}</td>
                        {(showRipParams || probe.toc.dataTrackCount > 0) && <td>{trackKindLabel(track)}</td>}
                        <td>
                          {track.kind !== "audio" ? (
                            <span className="muted">{tr("—（数据轨）")}</span>
                          ) : running ? (
                            <span className="cd-rip-title">
                              {form.titles[track.number]?.trim() || tr("曲目 ") + String(track.number).padStart(2, "0")}
                            </span>
                          ) : (
                            <input
                              className="cd-input bs-track-inline-input"
                              type="text"
                              value={form.titles[track.number] ?? ""}
                              onChange={(event) =>
                                updateFormField((current) => ({
                                  ...current,
                                  titles: {
                                    ...current.titles,
                                    [track.number]: event.target.value,
                                  },
                                }))
                              }
                              placeholder={tr("曲目 {0}", String(track.number).padStart(2, "0"))}
                              aria-label={tr("轨道 {0} 曲名", track.number)}
                            />
                          )}
                        </td>
                        {showRipParams && <>
                          <td className="mono">{framesToMsf(track.startLba)}</td>
                          <td className="mono">
                            {track.pregapFrames > 0 ? `${track.pregapFrames}f` : "—"}
                          </td>
                        </>}
                        <td className="mono">{framesToDuration(track.lengthFrames)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>

            </>
          )}

          <details className="cd-diagnostics" hidden={!probe || running}>
            <summary>{tr("添加歌词")}</summary>
            <CdLyricsPanel
              probeGeneration={probeGeneration}
              isCurrentDisc={isCurrentDisc}
              audioTracks={lyricsAudioTracks}
              album={form.album}
              albumArtist={form.albumArtist}
              disabled={running || startBusy || metadataBusy}
              onLyricsChange={handleLyricsChange}
            />
          </details>
          {ripLyrics !== null && (
            <div className="bs-inline-hint">
              {tr("本次抓轨将写入所选歌词。")}
            </div>
          )}
        </section>

        {/* 右栏：抓轨结果和校验报告 + 多源元数据与 Bangumi 音乐刮削 */}
        <section className="bs-fit-pane bs-pane-scroll bs-deck-side" hidden={running} aria-label={tr("抓轨报告与元数据刮削")}>
          {jobError !== null &&
            (() => {
              const cancelled = cdJob.terminal?.phase === "cancelled";
              return (
                <section
                  className={`card state-card${cancelled ? "" : " warn"}`}
                  aria-label={cancelled ? tr("抓轨已取消") : tr("抓轨失败")}
                >
                  <div className="card-head">
                    <h2 className="card-title">{cancelled ? tr("抓轨已取消") : tr("抓轨失败")}</h2>
                    <span className={`badge ${cancelled ? "neutral" : "error"}`}>
                      {cancelled ? tr("已取消") : tr("失败")}
                    </span>
                  </div>
                  <ErrorNote
                    title={cancelled ? tr("任务已取消") : tr("任务失败")}
                    message={jobError}
                    hint={jobHint}
                  />
                  {lastJob?.error?.stall !== null && lastJob?.error?.stall !== undefined && (
                    <div className="hint-line" role="alert">
                      <span className="badge warn">{tr("读盘停滞")}</span> {lastJob.error.stall.warning}
                      {lastJob.error.stall.trackNumber !== null
                        ? tr("（轨道 {0}，{1}/{2} 帧）", lastJob.error.stall.trackNumber, lastJob.error.stall.framesRead, lastJob.error.stall.framesTotal)
                        : ""}
                    </div>
                  )}
                </section>
              );
            })()}

          {result !== null && (
            <section className="card" aria-label={tr("抓轨结果")}>
              <div className="card-head">
                <h2 className="card-title">{tr("抓轨校验结果")}</h2>
                <span className="badge ok">{tr("完成")}</span>
                <span className="card-meta">
                  {result.albumTitle ?? tr("（无专辑标题）")}
                  {result.albumArtist !== null ? ` — ${result.albumArtist}` : ""} ·{" "}
                  {formatBytes(result.outputs.reduce((sum, output) => sum + output.sizeBytes, 0))} ·{" "}
                  {Math.round(result.elapsedMs / 1000)}s
                </span>
              </div>

              {result.readStall != null && (
                <p className="hint-line" role="alert">
                  <span className="badge warn">{tr("读盘停滞已恢复")}</span> {result.readStall.warning}
                </p>
              )}

              <dl className="kv cd-kv">
                <div className="kv-row">
                  <dt>{tr("输出目录")}</dt>
                  <dd className="mono cd-path-line">
                    {result.outputDir}
                    <CopyButton text={result.outputDir} label={tr("输出目录")} />
                    {canOpenOutputDir && (
                      <button
                        type="button"
                        className="btn small ghost"
                        onClick={() => {
                          void openOutputDir(result.outputDir).catch((error: unknown) => {
                            toast.pushError(tr("无法打开输出目录"), error, undefined, "user");
                          });
                        }}
                        title={tr("打开本次抓轨的输出目录")}
                      >
                        {tr("打开目录")}
                      </button>
                    )}
                  </dd>
                </div>
                <div className="kv-row">
                  <dt>{tr("SHA256 清单")}</dt>
                  <dd className="cd-path-line">
                    {result.manifestPath !== null ? (
                      <>
                        <span className="mono">{result.manifestPath}</span>
                        <CopyButton text={result.manifestPath} label={tr("SHA256 清单路径")} />
                        <span className="muted">
                          {tr("（{0} 个文件 · {1}）", result.manifestFiles, formatBytes(result.manifestBytes))}</span>
                      </>
                    ) : result.manifestError !== null ? (
                      <span className="badge warn">{tr("生成失败 · {0}", result.manifestError)}</span>
                    ) : (
                      <span className="muted">
                        {tr("未生成 · {0}", result.manifestSkippedReason ?? tr("本次未生成清单"))}
                      </span>
                    )}
                  </dd>
                </div>
                <div className="kv-row">
                  <dt>{tr("读偏移")}</dt>
                  <dd>
                    {result.readOffset >= 0 ? "+" : ""}
                    {result.readOffset}（{offsetSourceLabel(result.offsetSource)}
                    {result.offsetSubmissions !== null
                      ? tr("，{0} 次提交", result.offsetSubmissions)
                      : ""}
                    ）{" "}
                    <span className={`badge ${result.offsetVerified ? "ok" : "warn"}`}>
                      {result.offsetVerified ? tr("偏移已验证") : tr("偏移未验证")}
                    </span>{" "}
                    <span className="muted">
                      {result.offsetCalibration !== null
                        ? `${result.offsetCalibration.summary}${
                            result.offsetCalibration.verified
                              ? ""
                              : tr("；AR/CTDB 差异不代表抓轨错误")
                          }`
                        : offsetVerificationText(
                            result.offsetVerified,
                            result.offsetTableSource,
                            result.offsetTableRecords,
                            result.offsetTableDate,
                          )}
                    </span>
                  </dd>
                </div>
                <div className="kv-row">
                  <dt>{tr("HTOA / 元数据")}</dt>
                  <dd>
                    {htoaLabel(result.htoa)} ·{" "}
                    {result.metadataSource !== null ? (
                      <>
                        <span
                          className={`badge ${metadataSourceBadgeClass(
                            result.metadataSource.source,
                          )}`}
                        >
                          {metadataSourceLabel(result.metadataSource.source)}
                        </span>{" "}
                        <span className="mono">{result.metadataSource.id}</span>
                      </>
                    ) : (
                      tr("CD-TEXT / 手工输入")
                    )}
                  </dd>
                </div>
                {[
                  {
                    service: "AR",
                    presentation:
                      result.accurateRip === null
                        ? null
                        : arVerificationPresentation(result.accurateRip, result.offsetVerified),
                  },
                  {
                    service: result.repairApplied ? tr("CTDB（原始读盘）") : "CTDB",
                    presentation:
                      result.ctdb === null
                        ? null
                        : ctdbVerificationPresentation(result.ctdb, result.offsetVerified),
                  },
                ].map(({ service, presentation }) => (
                  <div className="kv-row" key={service}>
                    <dt>{service}</dt>
                    <dd>
                      {presentation === null ? (
                        tr("未启用")
                      ) : (
                        <>
                          <span className={`badge ${presentation.tone}`} title={presentation.title}>
                            {presentation.label}
                          </span>
                          {presentation.detail && ` ${presentation.detail}`}
                        </>
                      )}
                    </dd>
                  </div>
                ))}
                <div className="kv-row">
                  <dt>{tr("CTDB 修复")}</dt>
                  <dd>
                    {result.ctdbRepair !== null ? (
                      <>
                        <span className={`badge ${ctdbRepairBadgeClass(result.ctdbRepair)}`}>
                          {ctdbRepairStatusLabel(
                            result.ctdbRepair.status,
                            result.ctdbRepair.usedForEncoding,
                          )}
                        </span>{" "}
                        {result.ctdbRepair.message}
                        <CopyButton
                          text={ctdbRepairDetailText(result.ctdbRepair)}
                          label={tr("CTDB 云端纠错详情")}
                        />
                      </>
                    ) : (
                      tr("未应用")
                    )}
                  </dd>
                </div>
                <div className="kv-row">
                  <dt>{tr("最终编码源")}</dt>
                  <dd>{ctdbRepairEncodingSourceLabel(result.encodingSource)}</dd>
                </div>
              </dl>

              {result.ctdbRepair !== null &&
                ctdbRepairOutcomeKind(result.ctdbRepair) === "applied" && (
                  <div className="hint-line" role="status">
                    <strong>{tr("已应用 CTDB 修复：")}</strong>{tr("纠正")}{" "}
                    {result.ctdbRepair.correctedSymbols} {tr("个采样 /")}{" "}
                    {result.ctdbRepair.affectedSectors.length} {tr("个扇区，详情已另存。")}
                  </div>
                )}

              {result.ctdbRepair !== null &&
                ctdbRepairOutcomeKind(result.ctdbRepair) !== "applied" && (
                  <div className="hint-line" role="status">
                    {tr("CTDB 修复未应用（{0}）：{1}", ctdbRepairStatusLabel(
                      result.ctdbRepair.status,
                      result.ctdbRepair.usedForEncoding,
                    ), result.ctdbRepair.message)}
                  </div>
                )}

              {result.readAttempts.length > 1 && (
                <div className="cd-read-attempts">
                  <h3 className="cd-subhead">{tr("读盘记录（{0} 次）", result.readAttempts.length)}</h3>
                  <ul className="notes">
                    {result.readAttempts.map((attempt) => (
                      <li key={`attempt-${attempt.attempt}`}>
                        {tr("第 {0} 次 · {1}", attempt.attempt, attempt.message)}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              <div className="cd-table-wrap">
                <table className="cd-table">
                  <thead>
                    <tr>
                      <th scope="col">{tr("轨")}</th>
                      <th scope="col">{tr("曲名")}</th>
                      <th scope="col">EAC CRC</th>
                      <th scope="col">AR v1 / v2</th>
                      <th scope="col">{tr("读取状态")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {result.tracks.map((track) => {
                      const copy = cdTrackCopyPresentation(track, result.encodingSource);
                      return (
                        <tr key={track.number}>
                          <td>{String(track.number).padStart(2, "0")}</td>
                          <td>{track.title ?? "—"}</td>
                          <td className="mono">{track.eacCrc ?? "—"}</td>
                          <td className="mono">
                            {track.arV1 ?? "—"} / {track.arV2 ?? "—"}
                          </td>
                          <td>
                            <span className={`badge ${copy.tone}`} title={copy.title}>
                              {copy.label}
                            </span>
                            {copy.detail && ` ${copy.detail}`}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>

              <h3 className="cd-subhead">{tr("输出文件（{0}）", result.outputs.length)}</h3>
              <ul className="cd-output-list">
                {result.outputs.map((output) => (
                  <li key={output.path}>
                    <span className={`badge ${output.kind === "image" ? "ok" : "neutral"}`}>
                      {output.kind}
                    </span>
                    <span className="mono cd-path-line">
                      {output.fileName}
                      <CopyButton text={output.path} label={tr("{0} 路径", output.fileName)} />
                    </span>
                    <span className="muted">{formatBytes(output.sizeBytes)}</span>
                    {output.sha256 !== null && (
                      <span className="mono cd-sha" title={output.sha256}>
                        SHA-256 {output.sha256.slice(0, 16)}…
                      </span>
                    )}
                    {isExternalPlayablePath(output.path) && (
                      <ExternalPlayActions path={output.path} compact />
                    )}
                  </li>
                ))}
              </ul>

              {(result.logTextPath !== null || result.logJsonPath !== null) && (
                <div className="cd-log-paths">
                  {result.logTextPath !== null && (
                    <div className="mono cd-path-line">
                      log: {result.logTextPath}
                      <CopyButton text={result.logTextPath} label={tr("log 路径")} />
                    </div>
                  )}
                  {result.logJsonPath !== null && (
                    <div className="mono cd-path-line">
                      JSON: {result.logJsonPath}
                      <CopyButton text={result.logJsonPath} label={tr("JSON 附带文件路径")} />
                    </div>
                  )}
                </div>
              )}

              {result.logSummary.length > 0 && (
                <details className="cd-diagnostics">
                  <summary>{tr("抓轨日志摘要（{0} 行）", result.logSummary.length)}</summary>
                  <ul className="notes">
                    {result.logSummary.map((line, index) => (
                      <li key={`log-${index}`}>{line}</li>
                    ))}
                  </ul>
                </details>
              )}

              {result.warnings.length > 0 && (
                <details className="cd-diagnostics">
                  <summary>{tr("警告（{0}）", result.warnings.length)}</summary>
                  <ul className="notes">
                    {result.warnings.map((warning, index) => (
                      <li key={`warning-${index}`}>{warning}</li>
                    ))}
                  </ul>
                </details>
              )}
            </section>
          )}

          {/* 2. 多源元数据匹配与 Bangumi 音乐刮削（抓轨前填表内嵌封面，抓轨后也可对照核验） */}
          {canLookupCdMetadata && (
          <section className="card" aria-label={tr("多源元数据与封面检索")}>
            <div className="card-head">
              <h2 className="card-title">{tr("专辑信息")}</h2>
              <button
                type="button"
                className="btn small"
                onClick={() => void lookupMetadata()}
                disabled={
                  metadataBusy ||
                  probeBusy ||
                  running ||
                  startBusy ||
                  stopPlaybackBusy ||
                  probe === null
                }
              >
                {metadataBusy ? tr("查询中…") : tr("自动匹配专辑")}
              </button>
            </div>

            <label className="check-row" style={{ marginBottom: 8 }}>
              <input
                type="checkbox"
                checked={fetchCover}
                onChange={(event) => setFetchCover(event.target.checked)}
                disabled={metadataBusy || running}
              />
              {tr("同时获取专辑封面")}
            </label>

            {metadataError !== null && (
              <ErrorNote
                title={tr("元数据查询失败")}
                message={metadataError}
                hint={describeCdError(metadataError)}
                onDismiss={() => setMetadataError(null)}
              />
            )}

            {metadata !== null && (
              <>
                <p className="hint-line">
                  MusicBrainz：{metadata.musicbrainz.status}
                  {metadata.musicbrainz.discid !== null
                    ? ` · DiscID ${metadata.musicbrainz.discid}`
                    : ""}
                  {metadata.selected !== null
                    ? tr(" · 已选 {0}：{1}", metadataSourceLabel(metadata.selected.candidate.source), metadata.selected.candidate.title !== ""
                          ? metadata.selected.candidate.title
                          : metadata.selected.candidate.id)
                    : ""}
                </p>
                {metadata.warnings.length > 0 && (
                  <details className="cd-diagnostics">
                    <summary>{tr("元数据警告（{0}）", metadata.warnings.length)}</summary>
                    <ul className="notes">
                      {metadata.warnings.map((warning, index) => (
                        <li key={`metadata-warning-${index}`}>{warning}</li>
                      ))}
                    </ul>
                  </details>
                )}
                {metadata.selected !== null && metadata.selected.warnings.length > 0 && (
                  <details
                    key={`${metadata.selected.candidate.source}:${metadata.selected.candidate.id}`}
                    className="cd-diagnostics"
                    open={
                      metadata.selected.tracks.length === 0 &&
                      (metadata.selected.candidate.source === "itunes" ||
                        metadata.selected.candidate.source === "discogs")
                    }
                  >
                    <summary>{tr("候选说明（{0}）", metadata.selected.warnings.length)}</summary>
                    <ul className="notes">
                      {metadata.selected.warnings.map((warning, index) => (
                        <li key={`selected-warning-${index}`}>{warning}</li>
                      ))}
                    </ul>
                  </details>
                )}
                {metadata.cover !== null && metadata.cover.cachePath !== null && (
                  <div className="mono cd-path-line" style={{ margin: "6px 0" }}>
                    {tr("封面缓存：")}{metadata.cover.cachePath}
                    <CopyButton text={metadata.cover.cachePath} label={tr("封面缓存路径")} />
                  </div>
                )}

                {pendingCandidate !== null && (
                  <div className="cd-row cd-switch-confirm" role="alert">
                    <span>
                      {tr("改用「{0}」将覆盖手动编辑的专辑和曲目信息。", pendingCandidate.title !== "" ? pendingCandidate.title : pendingCandidate.id)}
                    </span>
                    <button
                      type="button"
                      className="btn small primary"
                      onClick={() => {
                        const target = pendingCandidate;
                        setPendingCandidate(null);
                        void loadCandidate(target);
                      }}
                      disabled={metadataBusy}
                    >
                      {tr("覆盖并切换")}
                    </button>
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() => setPendingCandidate(null)}
                    >
                      {tr("取消")}
                    </button>
                  </div>
                )}

                <CdMetadataCandidates
                  candidates={metadata.candidates}
                  sources={metadata.sources}
                  selected={selectedCandidate}
                  disabled={running || metadataBusy}
                  onSelect={requestCandidateSwitch}
                />
              </>
            )}

            <SearchBar label={tr("按名称搜索专辑或曲目")} placeholder={tr("搜索专辑或曲目")}
              value={searchText} onSearch={() => void runMetadataSearch()} disabled={running || searchBusy} busy={searchBusy}
              onChange={(text) => {
                setSearchText(text);
                if (!text.trim()) {
                  setSearchResult(null);
                  setSearchError(null);
                }
              }}>
              <select value={searchEntity} onChange={(event) => setSearchEntity(event.target.value as CdMetadataSearchEntity)}
                disabled={running || searchBusy} aria-label={tr("搜索类型")}>
                <option value="album">{tr("专辑")}</option>
                <option value="song">{tr("曲目")}</option>
              </select>
            </SearchBar>
            {searchError !== null && (
              <p className="hint-line" role="alert">
                {searchError}
              </p>
            )}
            {searchResult !== null && (
              <CdMetadataCandidates
                candidates={searchResult.candidates}
                sources={searchResult.sources}
                selected={null}
                disabled={running || metadataBusy || probe === null}
                onSelect={requestCandidateSwitch}
                name={`cd-metadata-search-${drive || "default"}`}
                legend={tr("搜索结果（{0}）", searchResult.candidates.length)}
                emptyHint={tr("无搜索结果。")}
              />
            )}

            <details className="cd-platform-url" style={{ marginTop: 10 }}>
              <summary>{tr("从音乐链接获取信息（实验性）")}</summary>
              {metadataSettings !== null && !metadataSettings.experimentalPlatformSources && (
                <p className="hint-line" role="note">
                  {tr("请先在下方设置中开启实验性平台源。")}
                </p>
              )}
              <div className="cd-row cd-search-row">
                <input
                  className="cd-input cd-search-input"
                  type="text"
                  value={platformUrlInput}
                  onChange={(event) => setPlatformUrlInput(event.target.value)}
                  placeholder="music.apple.com/… · open.spotify.com/… · music.163.com/song?id=…"
                  disabled={running || platformBusy}
                  spellCheck={false}
                  aria-label={tr("平台 URL")}
                />
                <button
                  type="button"
                  className="btn"
                  onClick={() => void runPlatformUrlLookup()}
                  disabled={
                    running ||
                    platformBusy ||
                    platformUrlInput.trim() === "" ||
                    metadataSettings?.experimentalPlatformSources !== true
                  }
                >
                  {platformBusy ? tr("查询中…") : tr("联网查询")}
                </button>
              </div>
              <p className="hint-line">{tr("仅查询公开页面。平台可能限制访问或返回不完整的信息。")}</p>
              {platformError !== null && (
                <p className="hint-line" role="alert">
                  {platformError}
                </p>
              )}
              {platformResult !== null && (
                <>
                  <CdMetadataCandidates
                    candidates={platformResult.candidates}
                    sources={platformResult.sources}
                    selected={null}
                    disabled={running || platformBusy}
                    onSelect={() => applyPlatformResult()}
                    name={`cd-platform-result-${drive || "default"}`}
                    legend={tr("解析结果（{0}）", platformResult.candidates.length)}
                    emptyHint={tr("未返回可用候选。")}
                  />
                  {platformResult.selected !== null && (
                    <div className="cd-row">
                      <button
                        type="button"
                        className="btn primary"
                        onClick={applyPlatformResult}
                        disabled={running || platformBusy}
                      >
                        {platformResult.cover?.status === "fetched" ? tr("应用专辑信息和封面") : tr("应用专辑信息")}
                      </button>
                    </div>
                  )}
                </>
              )}
            </details>
          </section>
          )}
          {!canLookupCdMetadata && (
            <section className="card" aria-label={tr("专辑信息与封面匹配（当前环境不可用）")}>
              <div className="card-head">
                <h2 className="card-title">{tr("专辑元数据与封面匹配")}</h2>
                <span className="badge neutral">{tr("桌面端功能")}</span>
              </div>
              <p className="hint-line" role="note">
                {tr("CD 元数据查询与封面设置仅桌面端可用。您仍可在左侧直接编辑专辑和曲目，或使用下方的 Bangumi 查询。")}
              </p>
            </section>
          )}

          {/* Bangumi 音乐刮削（动画/游戏 OST 音乐盘核心来源） */}
          <details className="cd-diagnostics">
            <summary>{tr("从 Bangumi 查找专辑")}</summary>
            <BangumiScrapeCard
              mode="music"
              keywordPrefill={bangumiPrefill}
              prefillHint={
                bangumiPrefill !== ""
                  ? tr("已按当前专辑/艺术家预填关键词")
                  : tr("输入专辑名或艺术家搜索 Bangumi 音乐条目")
              }
              disabled={probe === null || running || metadataBusy || startBusy}
              disabledReason={probe === null ? tr("先读取曲目，就能填入专辑信息") : null}
              onMusicApply={(res) => applyBangumiResult(res)}
            />
          </details>
          {pendingBangumiApply !== null && (
            <div className="cd-row cd-switch-confirm" role="alert">
              <span>
                {tr("应用「{0}」将覆盖手动编辑的信息与封面。", pendingBangumiApply.report.subject.displayName)}
              </span>
              <button
                type="button"
                className="btn small primary"
                onClick={() => applyBangumiResult(pendingBangumiApply, true)}
                disabled={running || startBusy}
              >
                {tr("覆盖并应用")}
              </button>
              <button
                type="button"
                className="btn small ghost"
                onClick={() => setPendingBangumiApply(null)}
              >
                {tr("取消")}
              </button>
            </div>
          )}
          {bangumiAppliedNote !== null && (
            <p className="hint-line" role="note">
              {bangumiAppliedNote}
            </p>
          )}

          {canUseCdMetadataSettings && (
            <details className="cd-diagnostics">
              <summary>{tr("专辑查询设置")}</summary>
              <div style={{ marginTop: 8 }}>
                <CdMetadataSettingsCard
                  settings={metadataSettings}
                  loading={settingsLoading}
                  disabled={running || metadataBusy || startBusy}
                  onSaved={(next) => setMetadataSettings(next)}
                />
              </div>
            </details>
          )}
        </section>
      </div>

      {/* R56：同盘播放占用冲突 → 弹窗确认「先停止播放并继续？」 */}
      {driveConflict !== null && (
        <div className="modal-backdrop" role="presentation">
          <div
            ref={conflictDialogRef}
            className="modal-card"
            role="dialog"
            aria-modal="true"
            aria-labelledby="cd-drive-conflict-title"
            aria-describedby="cd-drive-conflict-desc"
            tabIndex={-1}
          >
            <h2 id="cd-drive-conflict-title" className="modal-title">
              {tr("光驱正在播放中")}
            </h2>
            <p id="cd-drive-conflict-desc" className="modal-text">
              {tr("光驱")} <strong>{formatDriveBadge(driveConflict.drive)}</strong> {tr("正在播放。是否先停止播放并继续抓轨？")}
            </p>
            <pre className="modal-detail">{driveConflict.message}</pre>
            <div className="actions">
              <button
                type="button"
                className="btn primary"
                onClick={() => void stopPlaybackAndRetry()}
                disabled={stopPlaybackBusy}
              >
                {stopPlaybackBusy ? tr("停止播放并重试中…") : tr("先停止播放并继续")}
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
