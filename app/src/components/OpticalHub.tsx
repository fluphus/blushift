import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useAsyncTask } from "../hooks/useAsyncTask";
import { LIBMMBD_DEPLOY_GUIDE, findAacsBridgeFailureLog } from "../lib/aacs";
import { copyText } from "../lib/clipboard";
import { discMenuPlan } from "../lib/titlePreview";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  DISC_KIND_LABELS,
  describePlayerEvent,
  formatBytes,
  formatDriveBadge,
  formatTime,
  isValidDriveId,
  normalizeDriveId,
  playerEventKindLabel,
} from "../lib/format";
import {
  depsDeployLibmmbd,
  describeDriveLeaseError,
  describeLocalMediaError,
  dialogPickFile,
  dialogPickFolder,
  discCloseTray,
  discEjectTray,
  discProbeDrive,
  playerGetProperty,
  playerLoadfile,
  playerPlanLocalMedia,
  playerScreenshot,
  playerSetProperty,
  playerStart,
  playerStatus,
  playerStop,
  resolveJreHome,
  resolveMpvPath,
  toErrorMessage,
} from "../lib/ipc";
import type { PlayerPerFileOptions } from "../lib/ipc";
import {
  inferLocalSourceKind,
  setLocalMediaSource,
  useLocalMediaSource,
} from "../lib/localMediaSource";
import { discProbeCache } from "../lib/pageProbeCache";
import { libmmbdAvailability } from "../lib/probe";
import {
  getSelectedDrive,
  setSelectedDrive,
  useSelectedDrive,
} from "../lib/selectedDrive";
import type { ProbeRow } from "../lib/probe";
import type {
  DiscInfoDto,
  DriveSummary,
  LocalMediaPlanDto,
  PlayerEnv,
  PlayerEvent,
  PlayerStatus,
} from "../lib/types";
import {
  MEDIA_MODES, detectedPlayStation, mediaModeFor, hasMedia, preferredDrive, videoDiscName, type OpticalMediaMode,
} from "../lib/opticalMedia";
import type { DriveHardware } from "../hooks/useDriveHardware";
import { deviceKey } from "../lib/driveHardware";
import { DisclosureBody } from "./DisclosureBody";
import { DriveOverview } from "./DriveOverview";
import { DriveButton } from "./DriveButton";
import { DiscStart } from "./DiscStart";
import { PlatformSupportCard, type PlayStationActivity } from "./PlatformSupportCard";
import { CdPanel } from "./CdPanel";
import { useDiscEventsContext } from "./DiscEventsProvider";
import { isAbsoluteMediaPath } from "../lib/mediaPaths";
import { MediaIcon } from "./MediaStart";
import { CaptureHintsActive } from "./ExistingCaptureHint";
import { DiscRipPanel } from "./DiscRipPanel";
import { useGlobalTaskMonitor } from "./GlobalTaskMonitor";
import { usePlayerEventsContext } from "./PlayerEventsProvider";
import { useToast } from "./Toast";

export interface OpticalHubFocusRequest {
  seq: number;
  drive: string | null;
  mediaMode?: OpticalMediaMode;
  media?: DiscInfoDto;
}

export interface OpticalHubProps {
  hardware: DriveHardware;
  active: boolean;
  onOpen: () => void;
  onGoToHardware: () => void;
  navSlot: HTMLDivElement | null;
  toolbarSlot: HTMLDivElement | null;
  probe: ProbeRow[] | null;
  probeBusy: boolean;
  onRefreshProbe: () => void;
  onGoToDeps: () => void;
  focusRequest?: OpticalHubFocusRequest | null;
  onPlayStationActivity: (activity: PlayStationActivity | null) => void;
}

/** 侧栏只列物理光驱和本地文件。游戏镜像从本地文件打开，无需选中物理光驱。 */
type HubSlotKind = "drive" | "localMedia" | "psFiles";

type TopDrawerKind = "remote" | "drive" | null;

const IS_TAURI_RUNTIME =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** 截图目录记忆键（localStorage 不可用/隐私模式时只在本次会话有效）。 */
const SCREENSHOT_DIR_STORAGE_KEY = "blushift.player.screenshotDir";

/** 当前播放会话可附加的设备选项（`value` 仅内部传参用，界面展示用户语言）。 */
const PER_FILE_DEVICE_OPTIONS: ReadonlyArray<{
  value: "" | "bluray-device" | "dvd-device";
  label: string;
  hint: string;
}> = [
  {
    value: "",
    get label() { return tr("不指定设备"); },
    get hint() { return tr("按所填地址加载"); },
  },
  {
    value: "bluray-device",
    get label() { return tr("蓝光：光驱 / BDMV 目录"); },
    get hint() { return tr("光驱盘符（如 F:）或 BDMV 目录"); },
  },
  {
    value: "dvd-device",
    get label() { return tr("DVD：光驱 / ISO"); },
    get hint() { return tr("光驱盘符（如 D:）、DVD ISO 或目录"); },
  },
];

/** 读取上次截图目录（localStorage 不可用/隐私模式返回空串，不影响功能）。 */
function readScreenshotDir(): string {
  try {
    return window.localStorage.getItem(SCREENSHOT_DIR_STORAGE_KEY) ?? "";
  } catch {
    return "";
  }
}

/** 仅本地预校验：盘符绝对路径或 UNC 路径（最终写入由 mpv 决定，失败会展示原文）。 */
function isAbsoluteWindowsPath(path: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(path) || /^\\\\[^\\]/.test(path);
}

/**
 * 截图文件名（本地时间 + 毫秒 + 会话内序号）。
 *
 * 旧实现只到「秒」，同一秒内连续截图会得到同一个路径并互相覆盖（mpv 直接写目标文件）；
 * 毫秒仍可能重复（快速连点/时钟精度），因此再叠加调用方传入的单调序号，保证本次会话内
 * 每次截图唯一。文件名不含 Windows 非法字符（冒号已由紧凑时间格式避免）。
 */
function screenshotFileName(now: Date, sequence: number): string {
  const pad = (value: number, width = 2): string =>
    String(value).padStart(width, "0");
  const stamp =
    `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}` +
    `-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}` +
    `-${pad(now.getMilliseconds(), 3)}`;
  return `blushift-${stamp}-${pad(sequence, 3)}.png`;
}

/** 托盘操作方向（弹/收）；null = 无进行中的托盘操作。 */
type TrayAction = "eject" | "close";

function CopyBtn({ text, label = tr("复制") }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className="bs-deck-btn bs-deck-btn-xs"
      onClick={() => {
        void copyText(text).then((ok) => {
          if (!ok) return;
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1400);
        });
      }}
    >
      {copied ? tr("已复制") : label}
    </button>
  );
}

/**
 * 本地播放按钮文案（按扩展名区分真实意图）：
 * ISO → 镜像（蓝光进菜单 / DVD 正片）；视频文件 → 立即播放；否则按 BDMV 原盘目录。
 */
function localPlayButtonLabel(rawPath: string): string {
  const lower = rawPath.trim().toLowerCase();
  if (!lower) return tr("播放");
  if (lower.endsWith(".iso")) return tr("播放镜像");
  if (/\.(?:mkv|mp4|m2ts|ts|mov|avi|webm)$/u.test(lower)) return tr("播放视频");
  return tr("播放原盘菜单");
}

/**
 * 介质导航、选中的光驱和任务入口共用同一份状态。
 * 启动时只做免提权识别。播放、读取列表或备份均由用户发起。
 */
export function OpticalHub({
  active, onOpen, onGoToHardware, navSlot, toolbarSlot, hardware,
  probe,
  probeBusy,
  onRefreshProbe,
  onGoToDeps,
  focusRequest = null,
  onPlayStationActivity,
}: OpticalHubProps) {
  const toast = useToast();
  const {
    features,
    isWebUi,
    can: hostCan,
    reason: hostReason,
  } = useHostCapabilities();
  const {
    entries: eventEntries,
    latest: latestPlayerEvent,
    listenError,
    clearEntries,
    dismissListenError,
    noteSessionPid,
    beginSessionStart,
    endSessionStart,
    recordLocalStop,
  } = usePlayerEventsContext();
  const { latest: discEvent } = useDiscEventsContext();
  const { leasesLoaded, leasesByDrive, activeRips, activeProbes, beginLocalProbe } = useGlobalTaskMonitor();

  // ─── 物理光驱列表与盘片快速识别（按盘隔离）────────────────────────────────
  const { scan, loadDrives, drivesBusy, drivesError } = hardware;
  const drives = scan?.drives ?? null;

  /**
   * D12：本页不再持有「当前光驱」副本——盘符读写全应用同一 store（localStorage +
   * useSyncExternalStore）；本页只保留槽位种类（物理光驱 / 本地媒体）。切页 keep-alive
   * 与光驱选择相互独立。只有首次枚举、插盘和用户操作才会按需识别光盘。
   */
  const selectedDrive = useSelectedDrive();
  const [slotKind, setSlotKind] = useState<HubSlotKind>("drive");

  const [manualModeByDrive, setManualModeByDrive] = useState<
    Partial<Record<string, OpticalMediaMode>>
  >({});
  const [visitedCdDrives, setVisitedCdDrives] = useState<string[]>([]);
  const [visitedPs, setVisitedPs] = useState(false);
  const [mediaRevision, setMediaRevision] = useState<Record<string, number>>({});

  const [discByDrive, setDiscByDrive] = useState<Record<string, DiscInfoDto>>(() => ({
    ...discProbeCache.byDrive,
  }));
  const [probingByDrive, setProbingByDrive] = useState<Record<string, boolean>>({});
  const [probeErrByDrive, setProbeErrByDrive] = useState<Record<string, string>>({});
  const [menuStartBusy, setMenuStartBusy] = useState(false);
  // 同步防重入（state 更新要等下一次渲染；连点/回车重复触发时用它挡住第二次 playerStart）。
  const menuStartBusyRef = useRef(false);
  /** 手动托盘操作（弹/收）进行中；**只有用户点击按钮才会写入，绝不自动触发**。 */
  const [trayAction, setTrayAction] = useState<TrayAction | null>(null);

  // ─── 顶部会话控制抽屉（mpv 高级设置已移至「高级」页，本页不再重复渲染）──────
  const [topDrawer, setTopDrawer] = useState<TopDrawerKind>(null);

  // ─── 本地 BDMV / ISO / 视频文件直连播放 ──────────────────────────────────
  // 播放输入与抓取工作区（DiscRipPanel）的来源输入共享同一个 store：切 LOCAL / 切光驱
  // 槽位都不再清空另一侧；这里只写回输入值，**不自动播放**（播放仍由用户点按钮/回车触发）。
  const sharedLocalSource = useLocalMediaSource();
  const localPath = sharedLocalSource.value;
  const [enterPath, setEnterPath] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const [localPlan, setLocalPlan] = useState<LocalMediaPlanDto | null>(null);
  const [deployBusy, setDeployBusy] = useState(false);
  /**
   * 本地播放输入写入口：写回共享 store（保留用户输入原样；按动作/扩展名推断种类供
   * 抓取侧识别）。与手输一致，写入时清除上一次播放错误，但不启动播放。
   */
  const writeLocalPath = useCallback(
    (value: string) => {
      setLocalMediaSource(
        sharedLocalSource.kind === "dev" ? "dev" : inferLocalSourceKind(value, sharedLocalSource.kind),
        value,
      );
      if (localError !== null) setLocalError(null);
    },
    [localError, sharedLocalSource.kind],
  );

  // ─── mpv 会话实时状态 ───────────────────────────────────────────────────
  const [status, setStatus] = useState<PlayerStatus | null>(null);
  const [statusError, setStatusError] = useState<string | null>(null);
  const [paused, setPaused] = useState<boolean | null>(null);
  const [menuActive, setMenuActive] = useState<boolean | null>(null);

  // ─── 当前播放会话工具：加载媒体 / 截图（仅运行中可用）──────────────────
  const [loadUrl, setLoadUrl] = useState("");
  const [loadDeviceKind, setLoadDeviceKind] = useState<"" | "bluray-device" | "dvd-device">("");
  const [loadDevice, setLoadDevice] = useState("");
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loadNotice, setLoadNotice] = useState<string | null>(null);
  const [shotDir, setShotDir] = useState(readScreenshotDir);
  const [shotFlags, setShotFlags] = useState<"auto" | "video" | "window">("auto");
  const [shotError, setShotError] = useState<string | null>(null);
  const [shotNotice, setShotNotice] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const pidRef = useRef<number | null>(null);
  const pausedVersionRef = useRef(0);
  const menuVersionRef = useRef(0);
  const handledPlayerSeqRef = useRef(-1);
  const handledDiscSeqRef = useRef(-1);
  const handledFocusSeqRef = useRef(-1);
  const probeSeqByDriveRef = useRef<Record<string, number>>({});
  const lastRefresh = useRef<typeof scan>(null);
  const replaced = useRef(new Set<string>());
  const firstList = useRef(true);
  const startupScanned = useRef(false);
  const initialSelection = useRef(selectedDrive);
  const previousDrives = useRef(new Map<string, DriveSummary | null>(
    Object.keys(discProbeCache.byDrive).map((drive) => [drive, null]),
  ));
  /** 截图会话内序号：同秒/同毫秒连续截图也追加不同后缀，避免覆盖。 */
  const screenshotSeqRef = useRef(0);
  const leasesByDriveRef = useRef(leasesByDrive);
  leasesByDriveRef.current = leasesByDrive;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // R87：只读探测摘要（按盘）跨页缓存；「当前光驱」不再写入本缓存——D12 起唯一来源是
  // lib/selectedDrive（避免缓存与 store 两份选中态互相覆盖）。
  useEffect(() => {
    discProbeCache.byDrive = discByDrive;
  }, [discByDrive]);

  /**
   * 识别单盘（按盘 seq 防迟到结果覆盖）。
   *
   * - `auto=true`：启动、插盘或点选有盘的光驱。跳过有租约的盘，失败不弹错。
   * - `allowSpti`：R136 只有用户**显式点击「识别光盘」**才允许走提权 SPTI（可能弹 UAC）。
   *   自动/隐式路径（插盘事件、播放前兜底判型）必须为 false；这里再叠一层 `!auto` 兜底，
   *   防止将来把 `auto` 与 `allowSpti` 传混时 watcher 触发 UAC。
   */
  const probeDisc = useCallback(
    async (
      letter: string,
      auto: boolean,
      allowSpti = false,
    ): Promise<DiscInfoDto | null> => {
      if (!IS_TAURI_RUNTIME || !isValidDriveId(letter)) return null;
      if (auto && leasesByDriveRef.current.has(letter)) return null;
      // R136：自动识别不启动提权助手，读卷和必要的 TOC 由后端租约保护，见 COMMAND-CONTRACT §4.2。
      const allowSptiForCall = allowSpti && !auto;
      const seq = (probeSeqByDriveRef.current[letter] ?? 0) + 1;
      probeSeqByDriveRef.current[letter] = seq;
      setProbingByDrive((p) => ({ ...p, [letter]: true }));
      setProbeErrByDrive((p) => {
        const n = { ...p };
        delete n[letter];
        return n;
      });
      const endProbe = beginLocalProbe();
      try {
        const dto = await discProbeDrive(letter, allowSptiForCall);
        if (!mountedRef.current || probeSeqByDriveRef.current[letter] !== seq) return null;
        if (dto.driveLetter !== letter) throw new Error(tr("光驱已变化，请重新识别光盘。"));
        setDiscByDrive((p) => ({ ...p, [letter]: dto }));
        return dto;
      } catch (err) {
        if (!mountedRef.current || probeSeqByDriveRef.current[letter] !== seq) return null;
        // 识别失败时在当前光驱给出可重试的入口，后台失败不抢焦点或重复弹窗。
        if (allowSptiForCall) {
          setDiscByDrive((current) => {
            const next = { ...current };
            delete next[letter];
            return next;
          });
        }
        setProbeErrByDrive((p) => ({ ...p, [letter]: toErrorMessage(err) }));
        return null;
      } finally {
        endProbe();
        if (mountedRef.current && probeSeqByDriveRef.current[letter] === seq) {
          setProbingByDrive((p) => ({ ...p, [letter]: false }));
        }
      }
    },
    [beginLocalProbe],
  );

  const chooseMode = useCallback((drive: string, mode?: OpticalMediaMode) => {
    setManualModeByDrive((current) => {
      if (current[drive] === mode) return current;
      const next = { ...current };
      if (mode) next[drive] = mode;
      else delete next[drive];
      return next;
    });
  }, []);

  const clearMedia = useCallback((drive: string) => {
    probeSeqByDriveRef.current[drive] = (probeSeqByDriveRef.current[drive] ?? 0) + 1;
    setMediaRevision((current) => ({ ...current, [drive]: (current[drive] ?? 0) + 1 }));
    setProbingByDrive((current) => ({ ...current, [drive]: false }));
    setProbeErrByDrive((current) => ({ ...current, [drive]: "" }));
    setDiscByDrive((current) => {
      const next = { ...current };
      delete next[drive];
      return next;
    });
    chooseMode(drive);
  }, [chooseMode]);

  useLayoutEffect(() => {
    if (!drives) return;
    const present = new Map(drives.map((item) => [item.drive, item]));
    replaced.current.clear();
    for (const [drive, previous] of previousDrives.current) {
      const current = present.get(drive);
      // 卷不可读也可能是音乐 CD。仅在确认退盘、换驱或卷标变更时作废旧盘的曲目和草稿。
      const becameEmpty = current?.mediaPresent === false && previous?.mediaPresent !== false;
      const changedLabel = previous?.label && current?.label && previous.label !== current.label;
      if (!current || becameEmpty || changedLabel || (previous && deviceKey(previous) !== deviceKey(current))) {
        clearMedia(drive);
        replaced.current.add(drive);
      }
    }
    previousDrives.current = present;
    const selected = getSelectedDrive();
    const startup = !isWebUi && firstList.current && selected === initialSelection.current &&
      handledFocusSeqRef.current < 0 && handledDiscSeqRef.current < 0;
    firstList.current = false;
    setSelectedDrive(preferredDrive(drives, selected, startup));
  }, [clearMedia, drives, isWebUi]);

  useEffect(() => {
    void loadDrives();
  }, [loadDrives]);

  // 启动和手动刷新只补识别未知介质。保留已有的显式识别结果，不合成插盘事件或启动任务。
  useEffect(() => {
    if (!scan || !drives || !leasesLoaded || isWebUi || !IS_TAURI_RUNTIME) return;
    const manual = scan.reason === "refresh";
    if (startupScanned.current && (!manual || lastRefresh.current === scan)) return;
    startupScanned.current = true;
    if (manual) lastRefresh.current = scan;
    for (const drive of drives) {
      const id = drive.drive;
      // 替换设备的这一帧可能还持有旧盘的模式和探测结果，不能据此跳过新盘。
      const changed = replaced.current.has(id);
      if (!hasMedia(drive) || (!changed && manualModeByDrive[id]) || leasesByDrive.has(id) ||
          hardware.reports[id]?.test?.running ||
          activeRips.some((job) => job.drive === id) || activeProbes.some((job) => job.drive === id)) continue;
      if (manual) {
        if ((scan.target && scan.target !== id) ||
            (!changed && (probingByDrive[id] || mediaModeFor(discByDrive[id])))) continue;
      } else if (probeSeqByDriveRef.current[id] || discByDrive[id] ||
          discEvent?.event.drive === id || focusRequest?.drive === id) continue;
      void probeDisc(id, true);
    }
  }, [scan, drives, leasesLoaded, leasesByDrive, activeRips, activeProbes, hardware.reports, discByDrive,
    probingByDrive, manualModeByDrive, isWebUi, probeDisc, discEvent, focusRequest]);

  useEffect(() => {
    if (discEvent === null || discEvent.seq === handledDiscSeqRef.current) return;
    handledDiscSeqRef.current = discEvent.seq;
    const ev = discEvent.event;
    void loadDrives();
    if (!isValidDriveId(ev.drive)) return;
    if (ev.kind === "inserted" || ev.kind === "ejected") {
      // 插盘后的第一份系统枚举可能仍为空，不能再次清理并作废刚启动的识别。
      previousDrives.current.delete(ev.drive);
      clearMedia(ev.drive);
    }
    if (ev.kind === "ejected") return;
    // 只在等盘的首页跟随新盘。不打断另一台光驱、手动选择、本地文件或设置页。
    if (ev.kind === "inserted" && active && slotKind === "drive" && selectedDrive !== ev.drive) {
      const from = drives?.find((item) => item.drive === selectedDrive);
      if (from && !hasMedia(from) && !from.label && !discByDrive[from.drive] &&
        !manualModeByDrive[from.drive] && !probingByDrive[from.drive] &&
        !leasesByDrive.has(from.drive) && !activeRips.some((rip) => rip.drive === from.drive)) {
        setSelectedDrive(ev.drive);
      }
    }
    void probeDisc(ev.drive, true, false);
  }, [active, activeRips, clearMedia, discByDrive, discEvent, drives, leasesByDrive,
    loadDrives, manualModeByDrive, probeDisc, probingByDrive, selectedDrive, slotKind]);

  useEffect(() => {
    if (focusRequest === null || focusRequest.seq === handledFocusSeqRef.current) return;
    handledFocusSeqRef.current = focusRequest.seq;
    // 统一归一化（Windows "F" / Linux "sr0"）；null/空串/无法识别均视为「无物理光驱」。
    const requestedDrive = normalizeDriveId(focusRequest.drive);
    if (requestedDrive !== null) {
      setSlotKind("drive");
      setSelectedDrive(requestedDrive);
      void loadDrives();
      const media = focusRequest.media;
      if (media?.driveLetter === requestedDrive) {
        probeSeqByDriveRef.current[requestedDrive] = (probeSeqByDriveRef.current[requestedDrive] ?? 0) + 1;
        setProbingByDrive((current) => ({ ...current, [requestedDrive]: false }));
        setProbeErrByDrive((current) => ({ ...current, [requestedDrive]: "" }));
        setDiscByDrive((current) => ({ ...current, [requestedDrive]: media }));
      }
      if (focusRequest.mediaMode || media?.driveLetter === requestedDrive) {
        chooseMode(requestedDrive, focusRequest.mediaMode);
      }
    } else if (focusRequest.mediaMode === "ps") {
      setSlotKind("psFiles");
    } else if (focusRequest.mediaMode === "video") {
      // 从「硬件诊断」页无选择时跳转：保留原回退语义（聚焦物理光驱视图）。
      setSlotKind("drive");
      if (getSelectedDrive() === null) {
        setSelectedDrive(drives?.[0]?.drive ?? null);
      }
    } else if (focusRequest.mediaMode === undefined) {
      // 无盘符任务详情（ISO/目录/备份/无盘探测）：切 LOCAL，不沿用当前物理光驱。
      setSlotKind("localMedia");
    }
  }, [chooseMode, drives, focusRequest, loadDrives]);

  const resolveMediaModeFor = (drive: string) =>
    mediaModeFor(discByDrive[drive], manualModeByDrive[drive], activeRips.find((item) => item.drive === drive)?.kind);

  const currentDrive = slotKind === "drive" ? (selectedDrive ?? "") : "";
  useEffect(() => {
    setTopDrawer(null);
  }, [active, currentDrive, slotKind]);

  const currentMediaMode =
    slotKind === "drive" ? resolveMediaModeFor(currentDrive) : slotKind === "psFiles" ? "ps" : "video";

  // R87：只读探测摘要的「当前盘」缓存（供光盘页重挂恢复展示；不缓存选中态本身）。
  useEffect(() => {
    discProbeCache.last = currentDrive !== "" ? (discByDrive[currentDrive] ?? null) : null;
  }, [currentDrive, discByDrive]);

  useEffect(() => {
    const toEnsure = new Set<string>();
    if (slotKind === "drive" && currentMediaMode === "cd") {
      toEnsure.add(currentDrive);
    }
    for (const r of activeRips) {
      if (r.kind === "cdRip" && r.drive !== null) {
        toEnsure.add(r.drive);
      }
    }
    if (toEnsure.size === 0) return;
    setVisitedCdDrives((prev) => {
      let changed = false;
      const next = [...prev];
      for (const d of toEnsure) {
        if (!next.includes(d)) {
          next.push(d);
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [activeRips, currentDrive, currentMediaMode, slotKind]);

  const showPs = currentMediaMode === "ps";
  useEffect(() => {
    if (showPs) setVisitedPs(true);
  }, [showPs]);

  const showVideoWorkspace =
    slotKind === "localMedia" ||
    (slotKind === "drive" && currentMediaMode === "video");

  const lastVideoSourceRef = useRef<{ mode: "disc" | "nonDisc"; drive: string }>({
    mode: "disc",
    drive: currentDrive,
  });
  if (slotKind === "localMedia") {
    lastVideoSourceRef.current = { mode: "nonDisc", drive: "" };
  } else if (slotKind === "drive" && currentMediaMode === "video") {
    lastVideoSourceRef.current = { mode: "disc", drive: currentDrive };
  }
  const videoExternalSource = useMemo(
    () => ({ ...lastVideoSourceRef.current, drives }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [lastVideoSourceRef.current.mode, lastVideoSourceRef.current.drive, drives],
  );

  // ─── mpv 播放器状态轮询与传输控制 ───────────────────────────────────────
  const applyStatus = useCallback(
    (next: PlayerStatus) => {
      if (!mountedRef.current) return;
      const pidChanged = next.pid !== pidRef.current;
      setStatus(next);
      pidRef.current = next.pid;
      if (next.pid !== null) noteSessionPid(next.pid);
      setStatusError(null);
      if (pidChanged || !next.running) {
        pausedVersionRef.current += 1;
        menuVersionRef.current += 1;
        setPaused(null);
        setMenuActive(null);
      }
      if (!next.running) {
        setLocalPlan(null);
      }
    },
    [noteSessionPid],
  );

  const refreshPlayer = useCallback(async () => {
    if (!IS_TAURI_RUNTIME) return;
    try {
      const next = await playerStatus();
      applyStatus(next);
    } catch (err) {
      if (mountedRef.current) setStatusError(toErrorMessage(err));
    }
  }, [applyStatus]);

  useEffect(() => {
    if (latestPlayerEvent === null || latestPlayerEvent.seq === handledPlayerSeqRef.current) return;
    handledPlayerSeqRef.current = latestPlayerEvent.seq;
    const payload: PlayerEvent = latestPlayerEvent.event;
    if (pidRef.current !== null && payload.pid !== pidRef.current) return;
    if (payload.kind === "discMenuActive") {
      menuVersionRef.current += 1;
      setMenuActive(payload.active);
    } else if (payload.kind === "exit") {
      pausedVersionRef.current += 1;
      menuVersionRef.current += 1;
      setPaused(null);
      setMenuActive(null);
      setLocalPlan(null);
      void refreshPlayer();
    } else if (payload.kind === "disconnected") {
      setStatus((curr) => (curr === null ? curr : { ...curr, connected: false }));
    } else if (payload.kind === "startFile") {
      clearEntries();
    }
  }, [clearEntries, latestPlayerEvent, refreshPlayer]);

  useEffect(() => {
    if (!IS_TAURI_RUNTIME) return;
    let disposed = false;
    let timer: number | null = null;
    let tick = 0;
    let delayMs = 1000;
    /** 防止 visibilitychange 与已排队的 poll 并发造成双轮询链。 */
    let inFlight = false;

    const schedule = () => {
      if (!disposed) timer = window.setTimeout(() => void poll(), delayMs);
    };

    const poll = async () => {
      if (disposed || inFlight) return;
      inFlight = true;
      try {
        const next = await playerStatus();
        if (disposed) return;
        applyStatus(next);
        // P2 轮询收敛：会话运行 1s（播放状态需及时）；空闲 3s（仍能发现外部启动）；
        // 窗口不可见 ≥5s（keep-alive 页面常驻时避免后台空转）。切回可见立即补一次。
        delayMs =
          typeof document !== "undefined" && document.visibilityState === "hidden"
            ? 5000
            : next.running && next.connected
              ? 1000
              : 3000;
        if (next.running && next.connected) {
          tick += 1;
          if (tick % 2 === 0) {
            const pv = pausedVersionRef.current;
            const mv = menuVersionRef.current;
            const [pr, mr] = await Promise.allSettled([
              playerGetProperty("pause"),
              playerGetProperty("disc-menu-active"),
            ]);
            if (disposed || !mountedRef.current) return;
            if (
              pausedVersionRef.current === pv &&
              pr.status === "fulfilled" &&
              typeof pr.value === "boolean"
            ) {
              setPaused(pr.value);
            }
            if (
              menuVersionRef.current === mv &&
              mr.status === "fulfilled" &&
              typeof mr.value === "boolean"
            ) {
              setMenuActive(mr.value);
            }
          }
        }
      } catch (err) {
        if (!disposed && mountedRef.current) setStatusError(toErrorMessage(err));
      } finally {
        inFlight = false;
        schedule();
      }
    };

    // 窗口从后台恢复：清掉已排队的慢轮询，立即读取一次（之后按新频率续排）。
    const onVisibilityChange = () => {
      if (document.visibilityState !== "visible" || disposed) return;
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      delayMs = 1000;
      void poll();
    };

    void poll();
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      disposed = true;
      if (timer !== null) window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [applyStatus]);

  // ─── 全局播放会话检测（mpv 为全局单例）────────────────────────────────
  // 播放页与媒体页各有一个「播放原盘菜单」入口；只要已有播放会话（运行中的 mpv 或播放租约），
  // 本页不得再 start 新会话，否则会替换/中断正在看的会话。
  const playbackRunning = status?.running === true;
  const playbackLease = useMemo(
    () =>
      Array.from(leasesByDrive.values()).find(
        (lease) => lease.kind === "playback" && !lease.stale,
      ) ?? null,
    [leasesByDrive],
  );
  const playbackSessionActive = playbackRunning || playbackLease !== null;

  const running = playbackRunning;
  const ready = running && status?.connected === true;

  // ─── 一键启动蓝光 / UHD 蓝光 / DVD 原盘菜单播放（严格保持动态 OSC 参数契约） ──
  const startDiscMenuPlayback = useCallback(async () => {
    if (!isValidDriveId(currentDrive) || menuStartBusy || menuStartBusyRef.current) return;
    if (playbackSessionActive) {
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("正在播放"),
        message: tr("请先停止当前播放，再启动原盘菜单。"),
      });
      return;
    }
    menuStartBusyRef.current = true;
    setMenuStartBusy(true);
    beginSessionStart();
    try {
      let info: DiscInfoDto | null = discByDrive[currentDrive] ?? null;
      // R136：播放菜单前的兜底判型属于播放动作（不是「识别光盘」显式识别）→ allowSpti=false，
      // 保持免 UAC 文件系统回退；用户要 SPTI 权威判型请点「识别光盘」按钮。
      if (info === null || info.driveLetter !== currentDrive) {
        info = await probeDisc(currentDrive, false, false);
      }
      if (info === null) return;

      if (detectedPlayStation(info)) {
        setManualModeByDrive((current) => ({ ...current, [currentDrive]: "ps" }));
        return;
      }
      if (info.kind === "audioCd") {
        setManualModeByDrive((p) => ({ ...p, [currentDrive]: "cd" }));
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("检测到音乐 CD"),
          message: tr("光驱 {0} 中是音乐 CD，已切换到音乐 CD 页面。", formatDriveBadge(currentDrive)),
        });
        return;
      }
      if (!videoDiscName(info)) {
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("当前光盘没有影碟菜单"),
          message: `${DISC_KIND_LABELS[info.kind]}：${info.detail || tr("请插入蓝光、UHD 蓝光或 DVD 影碟")}`,
        });
        return;
      }

      const isDvd = info.kind === "dvd";
      const mpvPath = await resolveMpvPath();
      const jreHome = isDvd ? null : await resolveJreHome();
      const env: PlayerEnv = {};
      if (!isDvd && jreHome !== null) env.JAVA_HOME = jreHome;

      const started = await playerStart({
        mpvExe: mpvPath ?? "",
        ...discMenuPlan(currentDrive, isDvd),
        env: Object.keys(env).length > 0 ? env : null,
      });
      if (started.pid !== null) noteSessionPid(started.pid);
      applyStatus(started);
      if (!mountedRef.current) return;
      // 不自动展开会话控制抽屉：顶栏已显示 MPV/Pause/Stop 与会话控制开关，
      // 让固定头部保持紧凑，避免把下方抓轨/章节工作区挤小。
      toast.push({
        source: "task",
        kind: "success",
        title: tr("已打开原盘菜单"),
        message: tr("{0} 已进入全屏原盘菜单", formatDriveBadge(currentDrive)),
      });
    } catch (err) {
      const raw = toErrorMessage(err);
      toast.pushError(tr("启动光盘菜单失败"), err, describeDriveLeaseError(raw) ?? undefined, "user");
    } finally {
      endSessionStart();
      menuStartBusyRef.current = false;
      if (mountedRef.current) setMenuStartBusy(false);
    }
  }, [
    applyStatus,
    beginSessionStart,
    currentDrive,
    discByDrive,
    endSessionStart,
    menuStartBusy,
    noteSessionPid,
    playbackSessionActive,
    probeDisc,
    toast,
  ]);

  const actionTask = useAsyncTask((error) => {
    toast.pushError(tr("播放控制失败"), error, undefined, "user");
  });

  const stopTask = useAsyncTask((error) => {
    toast.pushError(tr("停止播放失败"), error, undefined, "user");
  });

  const togglePause = () => {
    void actionTask.run("pause", async () => {
      let current = paused ?? false;
      try {
        const val = await playerGetProperty("pause");
        if (typeof val === "boolean") current = val;
      } catch {
        // fallback
      }
      const next = !current;
      await playerSetProperty("pause", next);
      if (!mountedRef.current) return;
      pausedVersionRef.current += 1;
      setPaused(next);
    });
  };

  const stopPlayback = () => {
    void stopTask.run("stop", async () => {
      const stoppedPid = status?.pid ?? null;
      await playerStop();
      recordLocalStop("stop", stoppedPid);
      if (!mountedRef.current) return;
      pausedVersionRef.current += 1;
      menuVersionRef.current += 1;
      setPaused(null);
      setMenuActive(null);
      setLocalPlan(null);
      await refreshPlayer();
    });
  };

  // ─── 当前播放会话工具：加载媒体 / 截图 ──────────────────────────────────
  const sessionLoadTask = useAsyncTask((error) => {
    const raw = toErrorMessage(error);
    toast.pushError(
      tr("加载媒体失败"),
      error,
      describeDriveLeaseError(raw) ?? tr("请确认播放器正在运行。"),
        "user",
    );
    if (!mountedRef.current) return;
    setLoadNotice(null);
    setLoadError(raw);
  });
  const sessionScreenshotTask = useAsyncTask((error) => {
    toast.pushError(
      tr("截图失败"),
      error,
      tr("请确认截图目录存在且可写。"),
      "user",
    );
    if (!mountedRef.current) return;
    setShotNotice(null);
    setShotError(toErrorMessage(error));
  });

  /** 向当前播放会话加载媒体（不另起播放窗口；设备选项会先确认该盘未被占用）。 */
  const loadIntoSession = () => {
    if (!ready) {
      setLoadError(tr("当前没有正在进行的播放，请先开始播放。"));
      return;
    }
    const url = loadUrl.trim();
    if (url === "") {
      setLoadError(tr("请输入媒体地址或文件路径。"));
      return;
    }
    const perFileOpts: PlayerPerFileOptions = {};
    if (loadDeviceKind !== "") {
      const device = loadDevice.trim();
      if (device === "") {
        setLoadError(tr("已选择{0}，请填写对应的光驱盘符或目录。", loadDeviceKind === "bluray-device" ? tr("蓝光设备") : tr("DVD 设备")));
        return;
      }
      perFileOpts[loadDeviceKind] = device;
    }
    void sessionLoadTask.run("loadfile", async () => {
      setLoadError(null);
      setLoadNotice(null);
      await playerLoadfile(url, loadDeviceKind === "" ? null : perFileOpts);
      if (!mountedRef.current) return;
      setLoadNotice(url);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("已切换媒体"),
        message: url,
        detail: [
          tr("已切换当前播放的媒体。"),
          loadDeviceKind === ""
            ? tr("设备选项：未指定")
            : tr("设备选项：{0} {1}", loadDeviceKind === "bluray-device" ? tr("蓝光设备") : tr("DVD 设备"), perFileOpts[loadDeviceKind]),
        ].join("\n"),
      });
      await refreshPlayer();
    });
  };

  /** 记忆截图目录（localStorage 不可用不影响截图本身）。 */
  const persistShotDir = (value: string) => {
    try {
      window.localStorage.setItem(SCREENSHOT_DIR_STORAGE_KEY, value);
    } catch {
      // 隐私模式/存储配额不足：只在本次会话记忆。
    }
  };

  /**
   * 截图到指定目录（由播放器保存当前画面）。
   *
   * 仅做「目录非空 + 绝对路径」预校验；目录不存在/无权限等错误由播放器返回原文
   * （页内错误条可复制），不伪造成功。
   */
  const takeScreenshot = () => {
    if (!ready) {
      setShotError(tr("当前没有正在进行的播放，请先开始播放。"));
      return;
    }
    const rawDir = shotDir.trim();
    if (rawDir === "") {
      setShotError(tr("请先填写截图保存目录。"));
      return;
    }
    if (!isAbsoluteWindowsPath(rawDir)) {
      setShotError(tr("截图目录需为绝对路径（如 D:\\Pictures）。"));
      return;
    }
    const dir = rawDir.replace(/[\\/]+$/, "").replace(/\//g, "\\");
    const flags = shotFlags === "auto" ? (menuActive === true ? "window" : "video") : shotFlags;
    screenshotSeqRef.current += 1;
    const path = `${dir}\\${screenshotFileName(new Date(), screenshotSeqRef.current)}`;
    void sessionScreenshotTask.run("screenshot", async () => {
      setShotError(null);
      setShotNotice(null);
      await playerScreenshot(path, flags);
      if (!mountedRef.current) return;
      persistShotDir(dir);
      setShotNotice(path);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("已请求保存截图"),
        message: path,
        detail:
          shotFlags === "auto"
            ? tr("截图内容：{0}（自动选择）", flags === "window" ? tr("菜单窗口画面") : tr("正片视频画面"))
            : tr("截图内容：{0}", flags === "window" ? tr("菜单窗口画面") : tr("正片视频画面")),
      });
    });
  };

  const localPlaybackBlocked = playbackSessionActive || menuStartBusy;

  const localTask = useAsyncTask((error) => {
    const raw = toErrorMessage(error);
    toast.pushError(tr("本地播放失败"), error, describeDriveLeaseError(raw) ?? undefined, "user");
    if (!mountedRef.current) return;
    setLocalError(raw);
    setLocalPlan(null);
  });

  const startLocalMedia = () => {
    if (localPlaybackBlocked) {
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("正在播放"),
        message: tr("请先停止当前播放，再播放本地文件。"),
      });
      return;
    }
    const raw = localPath.trim();
    if (raw === "") {
      setLocalError(tr("请输入媒体路径。"));
      return;
    }
    void localTask.run("play-local", async () => {
      setLocalError(null);
      setLocalPlan(null);
      const plan = await playerPlanLocalMedia(raw);
      const mpvPath = await resolveMpvPath();
      const jreHome = plan.needsJavaHome ? await resolveJreHome() : null;
      const env: PlayerEnv = {};
      if (jreHome !== null) env.JAVA_HOME = jreHome;
      beginSessionStart();
      const started = await playerStart({
        mpvExe: mpvPath ?? "",
        url: plan.url,
        extraArgs: plan.extraArgs,
        env: Object.keys(env).length > 0 ? env : null,
      }).finally(endSessionStart);
      if (started.pid !== null) noteSessionPid(started.pid);
      applyStatus(started);
      if (!mountedRef.current) return;
      setLocalPlan(plan);
      toast.push({
        source: "task",
        kind: "success",
        title: tr("已启动播放"),
        message: `${plan.label}：${plan.path}`,
      });
    });
  };

  // ─── 原生选择器：只写回路径输入框（取消 = null 不提示；不自动播放/截图/加载）──
  const browseLocalMedia = useCallback(
    async (kind: "file" | "folder") => {
      const current = localPath.trim();
      try {
        const picked =
          kind === "folder"
            ? await dialogPickFolder({
                title: tr("选择 BDMV / 原盘目录"),
                defaultPath: isAbsoluteMediaPath(current) ? current : null,
              })
            : await dialogPickFile({
                title: tr("选择本地媒体文件"),
                defaultPath: isAbsoluteMediaPath(current) ? current : null,
                filters: [
                  {
                    name: tr("视频/镜像文件 (*.iso;*.mkv;*.m2ts;*.mp4;*.ts)"),
                    extensions: ["iso", "mkv", "m2ts", "mp4", "ts"],
                  },
                  { name: tr("所有文件"), extensions: [] },
                ],
              });
        if (picked === null) return;
        // 只写回共享来源（与抓取工作区同一 store）：目录按 BDMV 记；
        // 文件按扩展名推断 ISO / 本地视频文件（不自动播放、不影响另一侧输入）。
        setLocalMediaSource(
          kind === "folder" ? "bdmv" : inferLocalSourceKind(picked, sharedLocalSource.kind),
          picked,
        );
        setLocalError(null);
      } catch (error) {
        toast.pushError(
          tr("打开本地媒体选择器失败"),
          error,
          tr("系统选择器不可用，可直接输入路径。"),
          "user",
        );
      }
    },
    [localPath, sharedLocalSource.kind, toast],
  );

  /** 截图目录「浏览…」：只写回输入框并记住目录，**不自动截图**。 */
  const browseShotDir = useCallback(async () => {
    const current = shotDir.trim();
    try {
      const picked = await dialogPickFolder({
        title: tr("选择截图保存目录"),
        defaultPath: isAbsoluteWindowsPath(current) ? current : null,
      });
      if (picked === null) return;
      setShotDir(picked);
      persistShotDir(picked);
      if (shotError !== null) setShotError(null);
    } catch (error) {
      toast.pushError(
        tr("打开截图目录选择器失败"),
        error,
        tr("系统选择器不可用，可直接输入完整路径。"),
        "user",
      );
    }
  }, [shotDir, shotError, toast]);

  /** 会话加载媒体「浏览…」：只写回输入框，**不自动加载**（设备选项/运行守卫不变）。 */
  const browseLoadUrl = useCallback(async () => {
    const current = loadUrl.trim();
    try {
      const picked = await dialogPickFile({
        title: tr("选择要加载的媒体文件"),
        defaultPath: isAbsoluteWindowsPath(current) ? current : null,
        filters: [
          {
            name: tr("视频/镜像文件 (*.iso;*.mkv;*.m2ts;*.mp4;*.ts)"),
            extensions: ["iso", "mkv", "m2ts", "mp4", "ts"],
          },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      setLoadUrl(picked);
      if (loadError !== null) setLoadError(null);
    } catch (error) {
      toast.pushError(
        tr("打开媒体文件选择器失败"),
        error,
        tr("系统选择器不可用，可直接输入路径。"),
        "user",
      );
    }
  }, [loadError, loadUrl, toast]);

  const deployLibmmbdInline = useCallback(async () => {
    setDeployBusy(true);
    try {
      const res = await depsDeployLibmmbd();
      toast.push({ source: "task", kind: "success", title: tr("LibMMBD 部署完成"), message: res.message });
      onRefreshProbe();
    } catch (err) {
      toast.pushError(tr("部署 LibMMBD 失败"), err, undefined, "task");
    } finally {
      if (mountedRef.current) setDeployBusy(false);
    }
  }, [onRefreshProbe, toast]);

  // ─── 当前选中光驱状态派生 ────────────────────────────────────────────────
  const currentDisc = currentDrive !== "" ? (discByDrive[currentDrive] ?? null) : null;
  const currentProbeErr = currentDrive && !currentDisc ? (probeErrByDrive[currentDrive] || null) : null;
  const isCurrentProbing = currentDrive !== "" && Boolean(probingByDrive[currentDrive]);
  const testing = !!hardware.reports[currentDrive]?.test?.running;
  const currentDriveLease =
    currentDrive !== "" ? leasesByDrive.get(currentDrive) : undefined;
  const nonPlayLeaseHere =
    currentDriveLease !== undefined && currentDriveLease.kind !== "playback"
      ? currentDriveLease
      : undefined;
  /**
   * 手动弹出/收回托盘（**仅用户点击触发**；挂载/刷新/插盘事件一律不自动调用）。
   *
   * 与页面其它设备动作同门禁：无有效光驱 / 本盘有租约（播放/抓取/识别）/ 宿主不支持 → 不发 IPC；
   * 成功后刷新光驱列表（不自动探测/UAC）；WebUI 写确认头由浏览器桥统一处理。
   */
  const runTrayAction = useCallback(
    async (action: TrayAction) => {
      if (
        !isValidDriveId(currentDrive) ||
        trayAction !== null || testing ||
        currentDriveLease !== undefined
      ) {
        return;
      }
      setTrayAction(action);
      try {
        const message =
          action === "eject"
            ? await discEjectTray(currentDrive)
            : await discCloseTray(currentDrive);
        if (!mountedRef.current) return;
        toast.push({
          source: "user",
          kind: "success",
          title: action === "eject" ? tr("托盘已弹出") : tr("托盘已收回"),
          message,
        });
        await loadDrives();
      } catch (error) {
        if (!mountedRef.current) return;
        toast.pushError(
          action === "eject" ? tr("弹出托盘失败") : tr("收回托盘失败"),
          error,
          undefined,
          "user",
        );
      } finally {
        if (mountedRef.current) setTrayAction(null);
      }
    },
    [currentDrive, currentDriveLease, loadDrives, testing, toast, trayAction],
  );

  const trayBusyReason = testing ? tr("自检结束后可操作托盘") : trayAction !== null ? tr("托盘操作进行中…") : null;
  const trayLeaseReason =
    currentDriveLease !== undefined
      ? tr("光驱正被「{0}」占用，请等待其结束", currentDriveLease.kindLabel)
      : null;
  const ejectBlockedReason = !isValidDriveId(currentDrive)
    ? tr("请先选择物理光驱")
    : (trayLeaseReason ??
      (hostCan("disc_eject_tray")
        ? trayBusyReason
        : (hostReason("disc_eject_tray") ?? tr("当前环境不支持弹出托盘"))));
  const closeBlockedReason = !isValidDriveId(currentDrive)
    ? tr("请先选择物理光驱")
    : (trayLeaseReason ??
      (hostCan("disc_close_tray")
        ? trayBusyReason
        : (hostReason("disc_close_tray") ?? tr("当前环境不支持收回托盘"))));

  const canPlayMenu =
    isValidDriveId(currentDrive) &&
    nonPlayLeaseHere === undefined && !testing &&
    !menuStartBusy &&
    !playbackSessionActive &&
    !isCurrentProbing &&
    (currentDisc === null || !!videoDiscName(currentDisc));

  const libmmbd = libmmbdAvailability(probe);
  const aacsFailure =
    status !== null && status.logTail.length > 0
      ? findAacsBridgeFailureLog(status.logTail)
      : null;
  const showLibmmbdAlert =
    aacsFailure !== null ||
    (currentDisc !== null &&
      (currentDisc.kind === "uhdBluRay" || currentDisc.kind === "bluRay") &&
      libmmbd !== null && libmmbd.state !== "ok");

  const local = slotKind !== "drive";
  const driveInfo = drives?.find((drive) => drive.drive === currentDrive);
  const discLabel = currentDisc?.label?.trim() || driveInfo?.label?.trim();
  const discHint = nonPlayLeaseHere
    ? tr("光驱正在{0}，请稍后再播放。", nonPlayLeaseHere.kindLabel)
    : currentDisc && !videoDiscName(currentDisc)
      ? tr("没有识别到影碟。请在光驱选项中重新识别或切换类型。")
      : [discLabel && videoDiscName(currentDisc), currentDisc?.sizeBytes ? formatBytes(currentDisc.sizeBytes) : ""]
        .filter(Boolean).join(" · ");
  const blockedReason = trayLeaseReason ?? trayBusyReason;
  const openDrive = (drive: DriveSummary) => {
    const letter = drive.drive;
    setTopDrawer(null);
    setSlotKind("drive");
    setSelectedDrive(letter);
    onOpen();
    // 换驱时重新核对系统身份，不沿用同一盘符先前的厂商信息。
    if (!active || currentDrive !== letter) void loadDrives();
    // 之前被占用的光驱可在点选时补读。
    if (hasMedia(drive) && !resolveMediaModeFor(letter) && !discByDrive[letter] &&
        !probeErrByDrive[letter] && !probingByDrive[letter] && !trayAction) {
      void probeDisc(letter, true);
    }
  };
  const identify = () => {
    if (!currentDrive || isCurrentProbing || blockedReason) return;
    setTopDrawer(null);
    chooseMode(currentDrive);
    void probeDisc(currentDrive, false, true);
  };
  const playDisc = features.playback && (
    playbackSessionActive ? (
      <button type="button" className="btn primary" onClick={() => setTopDrawer("remote")}>{tr("播放控制")}</button>
    ) : (
      <button type="button" className="btn primary" disabled={!canPlayMenu}
        onClick={() => void startDiscMenuPlayback()} title={tr("全屏播放原盘菜单")}>
        <svg width="15" height="15" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
          <path d="M6 4v16l14-8Z" />
        </svg>
        {menuStartBusy ? tr("启动中…") : tr("播放影碟")}
      </button>
    )
  );
  const localName = localPath.trim().split(/[\\/]/).filter(Boolean).pop();
  const localFile = sharedLocalSource.kind === "file";
  const showPath = localPath !== "" || enterPath || localError !== null || localPlan !== null;
  const playLocal = features.playback && localPath.trim() && (
    <button type="button" className="btn primary"
      disabled={localTask.pending !== null || localPlaybackBlocked}
      title={localPlaybackBlocked ? tr("请先停止当前播放") : undefined}
      onClick={startLocalMedia}>
      {localTask.pending !== null ? tr("启动中…") : localPlayButtonLabel(localPath)}
    </button>
  );
  const openLocal = (
    <>
      <button type="button" className="btn primary" disabled={localTask.pending !== null}
        onClick={() => void browseLocalMedia("file")}>{tr("打开文件")}</button>
      <button type="button" className="btn" disabled={localTask.pending !== null}
        onClick={() => void browseLocalMedia("folder")}>{tr("打开文件夹")}</button>
    </>
  );
  const workspace = useRef<HTMLDivElement>(null);
  const revision = mediaRevision[currentDrive] ?? 0;
  // 换盘和换来源时回到新盘的主操作，不继承上一台设备的诊断滚动位置。
  useLayoutEffect(() => {
    if (workspace.current) workspace.current.scrollTop = 0;
  }, [currentDrive, revision, slotKind]);

  return (
    <div ref={workspace} className="bs-fit-page bs-optical-hub" data-drive-source={driveInfo?.drive} aria-label={tr("光盘播放、抓取与备份")}>
      {navSlot && createPortal(<>
        {drives?.length ? drives.map((drive) => (
          <DriveButton key={drive.drive} navigation drive={drive}
            selected={active && currentDrive === drive.drive}
            media={discByDrive[drive.drive]} probing={!!probingByDrive[drive.drive]}
            failed={!!probeErrByDrive[drive.drive]} manual={!!manualModeByDrive[drive.drive]}
            activity={activeRips.find((job) => job.drive === drive.drive) ?? leasesByDrive.get(drive.drive)}
            onSelect={() => openDrive(drive)}
          />
        )) : (
          <button type="button" className={active && !local ? "bs-nav-item is-active" : "bs-nav-item"}
            aria-current={active && !local ? "page" : undefined}
            onClick={() => { setSlotKind("drive"); onOpen(); }}>
            <MediaIcon kind="video" />
            <span className="bs-nav-text">{tr("光驱")}</span>
          </button>
        )}
        <button type="button" className={active && local ? "bs-nav-item is-active" : "bs-nav-item"}
          aria-current={active && local ? "page" : undefined} data-source="local"
          onClick={() => {
            // Returning from Settings should reopen the file tool with its draft.
            if (active || !local) setSlotKind("localMedia");
            onOpen();
          }}>
          <MediaIcon kind="localMedia" />
          <span className="bs-nav-text">{tr("本地文件")}</span>
        </button>
      </>, navSlot)}
      {toolbarSlot && createPortal(local ? (
        <span className="bs-page-title">{tr("本地文件")}</span>
      ) : (
        <>
          <span className="bs-page-title">{currentDrive ? formatDriveBadge(currentDrive) : tr("光盘")}</span>
          {discLabel && <span className="media-disc-label" title={discLabel}>{discLabel}</span>}
          <span className="media-toolbar-space" />
          {isValidDriveId(currentDrive) && <>
            <button type="button" className="media-toolbar-icon media-eject" disabled={ejectBlockedReason !== null}
              onClick={() => void runTrayAction("eject")} title={ejectBlockedReason ?? undefined} aria-label={tr("弹出光盘")}>
              <span aria-hidden="true">{tr("弹出光盘")}</span>
              <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.7"
                strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M4 14h16l-8-9-8 9Z" /><path d="M4 19h16" /></svg>
            </button>
            <button type="button" className="media-toolbar-icon media-options" title={tr("光驱选项")} aria-label={tr("光驱选项")}
              aria-expanded={topDrawer === "drive"} aria-controls="drive-options"
              onClick={() => {
                if (topDrawer !== "drive" && workspace.current) workspace.current.scrollTop = 0;
                setTopDrawer((open) => open === "drive" ? null : "drive");
              }}>
              <svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <rect x="3" y="10.5" width="18" height="3" rx="9" ry="1.5" />
                <circle cx="12" cy="12" r="1.5" />
                <rect x="3" y="10.5" width="18" height="3" rx="9" ry="1.5" />
              </svg>
            </button>
          </>}
        </>
      ), toolbarSlot)}

      {isValidDriveId(currentDrive) && (
        <DisclosureBody id="drive-options" open={topDrawer === "drive"}>
          <div className="media-drive-options" role="group" aria-label={tr("光驱选项")}>
            {IS_TAURI_RUNTIME && (
              <button
                type="button"
                className="bs-deck-btn bs-deck-btn-sm"
                disabled={isCurrentProbing || !!blockedReason}
                onClick={identify}
                title={tr("识别光盘类型与容量；首次可能需要管理员权限")}
              >
                {isCurrentProbing ? tr("识别中…") : tr("识别光盘")}
              </button>
            )}
            {(drives?.length ?? 0) > 1 && (
              <button type="button" className="bs-deck-btn bs-deck-btn-sm"
                onClick={() => { setTopDrawer(null); onGoToHardware(); }}>{tr("批量诊断")}</button>
            )}
            <label className="media-mode-choice">
              {tr("光盘类型")}
              <select aria-label={tr("光盘类型")} value={manualModeByDrive[currentDrive] ?? ""}
                disabled={isCurrentProbing || !!blockedReason}
                onChange={(event) => {
                  const mode = MEDIA_MODES.find(({ id }) => id === event.target.value);
                  chooseMode(currentDrive, mode?.id);
                  setTopDrawer(null);
                }}>
                <option value="">{tr("自动识别")}</option>
                {MEDIA_MODES.map(({ id, label }) => <option key={id} value={id}>{label}</option>)}
              </select>
            </label>
            <button type="button" className="bs-deck-btn bs-deck-btn-sm"
              onClick={() => void runTrayAction("close")} disabled={closeBlockedReason !== null}
              title={closeBlockedReason ?? tr("仅适用于电动托盘")}>
              {trayAction === "close" ? tr("收回中…") : tr("收回托盘")}
            </button>
          </div>
        </DisclosureBody>
      )}
      <section className="bs-hub-header" aria-label={tr("播放控制")}>
        {features.playback && (running || eventEntries.length > 0 || topDrawer === "remote" || listenError !== null) && (
          <div className="bs-bay-tools">
            {running && (
              <>
                <span className="bs-chip bs-chip-ok">
                  {status?.mediaDrive && `${formatDriveBadge(status.mediaDrive)} · `}
                  {menuActive ? tr("播放菜单") : paused ? tr("已暂停") : tr("播放中")}
                </span>
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-sm"
                  disabled={!ready || actionTask.pending !== null || stopTask.pending !== null}
                  onClick={togglePause}
                >
                  {paused === true ? tr("▶ 继续") : tr("⏸ 暂停")}
                </button>
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-sm bs-deck-btn-danger"
                  disabled={stopTask.pending !== null}
                  onClick={stopPlayback}
                >
                  {stopTask.pending !== null ? tr("停止中…") : tr("■ 停止")}
                </button>
              </>
            )}

            <button
              type="button"
              className={`bs-deck-btn bs-deck-btn-sm${topDrawer === "remote" ? " bs-deck-btn-cyan" : ""}`}
              aria-expanded={topDrawer === "remote"}
              onClick={() => setTopDrawer((curr) => (curr === "remote" ? null : "remote"))}
              title={
                running
                  ? tr("展开可切换媒体、截图或查看事件")
                  : tr("打开播放控制")
              }
            >
              {tr("播放控制")}
            </button>
          </div>
        )}

        {/* 当切到「本地镜像 / 视频」槽位时：直接播放 BDMV 原盘菜单 / ISO / 视频文件 */}
        {slotKind === "localMedia" && showPath && (
          <div className="bs-cinema-hero" role="region" aria-label={tr("本地镜像与原盘目录直接播放")}>
            <div className="bs-local-play-row">
              <div className="bs-local-play-inputs">
                <input
                  type="text"
                  className="bs-text-input"
                  value={localPath}
                  spellCheck={false}
                  autoComplete="off"
                  aria-label={tr("本地媒体路径")}
                  autoFocus={enterPath}
                  placeholder={sharedLocalSource.kind === "dev" ? tr("输入设备地址") : tr("输入文件或文件夹的完整路径")}
                  onChange={(e) => {
                    writeLocalPath(e.target.value);
                  }}
                  onKeyDown={(e) => {
                    if (
                      e.key === "Enter" &&
                      features.playback &&
                      localTask.pending === null
                    ) {
                      startLocalMedia();
                    }
                  }}
                />
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-xs"
                  disabled={localTask.pending !== null}
                  title={tr("选择本地视频或 ISO")}
                  onClick={() => void browseLocalMedia("file")}
                >
                  {tr("选文件")}
                </button>
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-xs"
                  disabled={localTask.pending !== null}
                  title={tr("选择 BDMV 目录")}
                  onClick={() => void browseLocalMedia("folder")}
                >
                  {tr("选文件夹")}
                </button>
                {!localPath && enterPath && (
                  <button type="button" className="btn ghost" onClick={() => setEnterPath(false)}>{tr("取消")}</button>
                )}
              </div>
            </div>
            {!features.playback && (
              <div className="capability-note">
                {tr("请在桌面应用中播放本地文件。")}
              </div>
            )}
            {localPlan !== null && (
              <div className="bs-safe-note" style={{ marginTop: 8 }}>
                {tr("正在播放")} {localPlan.label}：<code className="mono">{localPlan.url}</code>
              </div>
            )}
            {localError !== null && (
              <div className="bs-error-strip" role="alert" style={{ marginTop: 8 }}>
                <div className="bs-error-strip-main">
                  <code className="bs-error-strip-code">{localError}</code>
                  {describeLocalMediaError(localError) && (
                    <span className="bs-error-strip-hint">
                      {describeLocalMediaError(localError)}
                    </span>
                  )}
                </div>
                <CopyBtn text={localError} />
              </div>
            )}
          </div>
        )}

        {/* 加密蓝光 / UHD 蓝光缺 LibMMBD 时页内一键部署提醒 */}
        {showVideoWorkspace && showLibmmbdAlert && (
          <div className="bs-notice-strip bs-notice-warn" role="note" style={{ margin: "0 22px 8px" }}>
            <div className="bs-notice-text">
              <details>
                <summary>{tr("播放加密蓝光需要安装播放组件")}</summary>
                {aacsFailure ?? libmmbd?.detail}
                {tr(LIBMMBD_DEPLOY_GUIDE)}
              </details>
            </div>
            <div className="bs-policy-btns">
              {features.depsInstall && (
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-sm bs-deck-btn-cyan"
                  disabled={deployBusy || !IS_TAURI_RUNTIME}
                  onClick={() => void deployLibmmbdInline()}
                >
                  {deployBusy ? tr("部署中…") : tr("安装播放组件")}
                </button>
              )}
              <button
                type="button"
                className="bs-deck-btn bs-deck-btn-sm"
                onClick={onGoToDeps}
              >
                {tr("运行环境")}
              </button>
            </div>
            {!features.depsInstall && (
              <div className="capability-note">{tr("组件安装与部署仅桌面端可用")}</div>
            )}
          </div>
        )}

        {drivesError !== null && (
          <div className="bs-error-strip" role="alert" style={{ margin: "6px 22px" }}>
            <div className="bs-error-strip-main">
              <span className="bs-error-strip-title">{tr("无法获取光驱列表")}</span>
              <code className="bs-error-strip-code">{drivesError}</code>
            </div>
            <CopyBtn text={drivesError} />
          </div>
        )}

        {currentMediaMode && currentProbeErr !== null && (
          <div className="bs-notice-strip" role="status">
            <details className="bs-notice-text">
              <summary>{tr("未能识别光盘，已使用手动选择的类型")}</summary>
              <code>{currentProbeErr}</code>
            </details>
            <button type="button" className="bs-deck-btn bs-deck-btn-sm" disabled={!!blockedReason || isCurrentProbing}
              onClick={identify}>{tr("重新识别光盘")}</button>
          </div>
        )}

        {/* 播放会话控制抽屉（默认收起，由顶栏「会话控制」按钮展开）：只做会话控制与工具，菜单操作交给 mpv 窗口 */}
        {topDrawer === "remote" && (
          <div className="bs-hub-drawer bs-hub-drawer-scroll" role="region" aria-label={tr("播放控制与状态")}>
            <div className="bs-hub-remote-grid">
              <div className="bs-hub-remote-side">
                <div className="bs-command-actions">
                  <button
                    type="button"
                    className="bs-deck-btn"
                    disabled={!ready || actionTask.pending !== null || stopTask.pending !== null}
                    onClick={togglePause}
                  >
                    {paused === true ? tr("▶ 继续") : tr("⏸ 暂停")}
                  </button>
                  <button
                    type="button"
                    className="bs-deck-btn bs-deck-btn-danger"
                    disabled={!running || stopTask.pending !== null}
                    onClick={stopPlayback}
                  >
                    {tr("■ 停止播放")}
                  </button>
                </div>

                {statusError !== null && (
                  <div className="bs-error-strip" role="alert">
                    <code className="bs-error-strip-code">{statusError}</code>
                    <CopyBtn text={statusError} />
                  </div>
                )}
                {listenError !== null && IS_TAURI_RUNTIME && (
                  <div className="bs-error-strip" role="alert">
                    <code className="bs-error-strip-code">{listenError}</code>
                    <button
                      type="button"
                      className="bs-deck-btn bs-deck-btn-xs"
                      onClick={dismissListenError}
                    >
                      {tr("关闭")}
                    </button>
                  </div>
                )}

                {eventEntries.length > 0 && (
                  <details className="bs-flat-details">
                    <summary>
                      <span>{tr("播放器事件（{0}）", eventEntries.length)}</span>
                      <button
                        type="button"
                        className="bs-deck-btn bs-deck-btn-xs"
                        onClick={(e) => {
                          e.preventDefault();
                          clearEntries();
                        }}
                      >
                        {tr("清空")}
                      </button>
                    </summary>
                    <ul className="bs-compact-list">
                      {eventEntries.slice(0, 8).map(({ id, at, event }) => (
                        <li key={id}>
                          <span className="mono is-dim">{formatTime(at)}</span>
                          <strong>{playerEventKindLabel(event)}</strong>
                          <span>{describePlayerEvent(event)}</span>
                        </li>
                      ))}
                    </ul>
                  </details>
                )}
              </div>
            </div>

            {/* ═══ 会话工具：向运行中的播放器加载媒体 / 截图（合并到会话控制抽屉内）═══ */}
            {running && (
              <div className="bs-hub-session-tools" role="region" aria-label={tr("切换媒体与截图")}>
                <div className="bs-hub-session-sep" aria-hidden="true" />
                <div
                  className="bs-hub-substrip"
                  style={{ background: "transparent", borderTop: "none", padding: "0 0 8px" }}
                >
                  <div className="bs-hub-substrip-left">
                    <span className="bs-section-tag">SESSION</span>
                    <strong>{tr("当前播放")}</strong>
                    <span className="bs-chip bs-chip-ok">
                      MPV{status?.connected === true ? tr(" · 已连接") : tr(" · 正在连接")}
                    </span>
                  </div>
                </div>

                <div className="bs-local-play-row">
                  <div className="bs-local-play-label">
                    <strong>{tr("切换媒体")}</strong>
                  </div>
                  <div className="bs-local-play-inputs">
                    <input
                      type="text"
                      className="bs-text-input"
                      value={loadUrl}
                      spellCheck={false}
                      autoComplete="off"
                      aria-label={tr("要加载的媒体地址或路径")}
                      placeholder={tr("目录或文件路径")}
                      onChange={(e) => {
                        setLoadUrl(e.target.value);
                        if (loadError !== null) setLoadError(null);
                      }}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" && sessionLoadTask.pending === null) loadIntoSession();
                      }}
                    />
                    <button
                      type="button"
                      className="bs-deck-btn bs-deck-btn-xs"
                      disabled={sessionLoadTask.pending !== null}
                      title={tr("选择媒体文件")}
                      onClick={() => void browseLoadUrl()}
                    >
                      {tr("浏览…")}
                    </button>
                    <select
                      className="cd-select"
                      value={loadDeviceKind}
                      aria-label={tr("加载时使用的设备选项")}
                      onChange={(e) => {
                        setLoadDeviceKind(e.target.value as "" | "bluray-device" | "dvd-device");
                        setLoadError(null);
                      }}
                    >
                      {PER_FILE_DEVICE_OPTIONS.map((option) => (
                        <option key={option.value} value={option.value} title={option.hint}>
                          {option.label}
                        </option>
                      ))}
                    </select>
                    <input
                      type="text"
                      className="bs-text-input"
                      value={loadDevice}
                      spellCheck={false}
                      autoComplete="off"
                      aria-label={tr("设备路径（如 F: 或 BDMV 目录）")}
                      placeholder={tr("F:　或　D:\\BDMV")}
                      disabled={loadDeviceKind === ""}
                      title={
                        loadDeviceKind === ""
                          ? tr("先选择设备类型")
                          : PER_FILE_DEVICE_OPTIONS.find((option) => option.value === loadDeviceKind)?.hint
                      }
                      onChange={(e) => {
                        setLoadDevice(e.target.value);
                        if (loadError !== null) setLoadError(null);
                      }}
                    />
                    <button
                      type="button"
                      className="bs-deck-btn"
                      disabled={!ready || sessionLoadTask.pending !== null || loadUrl.trim() === ""}
                      onClick={loadIntoSession}
                      aria-label={tr("加载媒体")}
                      title={tr("切换当前播放的媒体")}
                    >
                      {sessionLoadTask.pending !== null ? tr("加载中…") : tr("加载")}
                    </button>
                  </div>
                </div>
                <details className="bs-flat-details" style={{ marginTop: 6 }}>
                  <summary>{tr("支持的播放地址")}</summary>
                  <p className="bs-diag-note" style={{ margin: 0 }}>
                    {tr("支持")} <code className="mono">bd://menu</code>、<code className="mono">dvd://menu</code>{tr("、 BDMV 目录、ISO 或视频文件路径。")}
                  </p>
                </details>
                {loadNotice !== null && (
                  <div className="bs-safe-note" style={{ marginTop: 6 }} role="status">
                    {tr("已请求加载：")}<code className="mono">{loadNotice}</code>
                  </div>
                )}
                {loadError !== null && (
                  <div className="bs-error-strip" role="alert" style={{ marginTop: 6 }}>
                    <div className="bs-error-strip-main">
                      <span className="bs-error-strip-title">{tr("加载媒体失败")}</span>
                      <code className="bs-error-strip-code">{loadError}</code>
                      {describeDriveLeaseError(loadError) && (
                        <span className="bs-error-strip-hint">{describeDriveLeaseError(loadError)}</span>
                      )}
                    </div>
                    <div className="bs-error-strip-actions">
                      <CopyBtn text={loadError} />
                      <button
                        type="button"
                        className="bs-deck-btn bs-deck-btn-xs"
                        onClick={() => setLoadError(null)}
                      >
                        {tr("关闭")}
                      </button>
                    </div>
                  </div>
                )}

                <div className="bs-local-play-row" style={{ marginTop: 10 }}>
                  <div className="bs-local-play-label">
                    <strong>{tr("截图")}</strong>
                  </div>
                  <div className="bs-local-play-inputs">
                    <input
                      type="text"
                      className="bs-text-input"
                      value={shotDir}
                      spellCheck={false}
                      autoComplete="off"
                      aria-label={tr("截图保存目录")}
                      placeholder={tr("截图保存目录")}
                      onChange={(e) => {
                        setShotDir(e.target.value);
                        if (shotError !== null) setShotError(null);
                      }}
                      onBlur={() => persistShotDir(shotDir.trim())}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" && sessionScreenshotTask.pending === null) takeScreenshot();
                      }}
                    />
                    <button
                      type="button"
                      className="bs-deck-btn bs-deck-btn-xs"
                      disabled={sessionScreenshotTask.pending !== null}
                      title={tr("选择截图目录")}
                      onClick={() => void browseShotDir()}
                    >
                      {tr("浏览…")}
                    </button>
                    <select
                      className="cd-select"
                      value={shotFlags}
                      aria-label={tr("截图内容设置")}
                      onChange={(e) => setShotFlags(e.target.value as "auto" | "video" | "window")}
                    >
                      <option value="auto">{tr("自动（菜单截窗口，正片截视频）")}</option>
                      <option value="video">{tr("视频画面（不含叠加层）")}</option>
                      <option value="window">{tr("窗口画面（含菜单与叠加层）")}</option>
                    </select>
                    <button
                      type="button"
                      className="bs-deck-btn"
                      disabled={!ready || sessionScreenshotTask.pending !== null || shotDir.trim() === ""}
                      onClick={takeScreenshot}
                      aria-label={tr("保存当前画面截图")}
                      title={tr("截取当前画面，自动命名")}
                    >
                      {sessionScreenshotTask.pending !== null ? tr("截图中…") : tr("截图")}
                    </button>
                  </div>
                </div>
                {shotNotice !== null && (
                  <div className="bs-safe-note" style={{ marginTop: 6 }} role="status">
                    {tr("已请求截图：")}<code className="mono">{shotNotice}</code>
                    <CopyBtn text={shotNotice} label={tr("复制路径")} />
                  </div>
                )}
                {shotError !== null && (
                  <div className="bs-error-strip" role="alert" style={{ marginTop: 6 }}>
                    <div className="bs-error-strip-main">
                      <span className="bs-error-strip-title">{tr("截图失败")}</span>
                      <code className="bs-error-strip-code">{shotError}</code>
                      <span className="bs-error-strip-hint">{tr("请检查目录是否存在且可写。")}</span>
                    </div>
                    <div className="bs-error-strip-actions">
                      <CopyBtn text={shotError} />
                      <button
                        type="button"
                        className="bs-deck-btn bs-deck-btn-xs"
                        onClick={() => setShotError(null)}
                      >
                        {tr("关闭")}
                      </button>
                    </div>
                  </div>
                )}
                {!ready && (
                  <div className="bs-safe-note" style={{ marginTop: 6 }} role="note">
                   {tr("播放器正在连接…")}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
      </section>

      {/* ─── 第二级主体工作区（全部采用 hidden 保活，多光驱并发零丢状态） ─── */}

      {showPs || visitedPs ? (
        <div className="bs-fit-pane bs-pane-scroll ps-workspace" hidden={!showPs}>
          <PlatformSupportCard
            drive={selectedDrive ?? ""}
            platform={detectedPlayStation(discByDrive[selectedDrive ?? ""])}
            revision={mediaRevision[selectedDrive ?? ""] ?? 0}
            onReturnToLocal={slotKind === "psFiles" ? () => setSlotKind("localMedia") : undefined}
            onActivity={onPlayStationActivity}
          />
        </div>
      ) : null}

      {!local && !currentMediaMode && (
        <DiscStart
          connected={!!driveInfo}
          searching={drivesBusy || drives === null}
          hasDisc={!!driveInfo && hasMedia(driveInfo)}
          probing={isCurrentProbing}
          blocked={blockedReason ?? undefined}
          disc={currentDisc}
          error={currentProbeErr}
          onIdentify={identify}
          onRefresh={() => void loadDrives("refresh")}
          onOpenLocal={() => setSlotKind("localMedia")}
          onChoose={(mode) => chooseMode(currentDrive, mode)}
        />
      )}
      <div
        className="bs-fit-pane"
        hidden={!showVideoWorkspace || (slotKind === "drive" && !currentDrive)}
      >
        <CaptureHintsActive.Provider value={active && showVideoWorkspace && (slotKind !== "drive" || !!currentDrive)}>
          <DiscRipPanel
            onGoToDeps={onGoToDeps}
            probe={probe}
            probeBusy={probeBusy}
            onRefreshProbe={onRefreshProbe}
            playerRunning={running}
            externalSource={videoExternalSource}
            sourceStart={local ? {
              title: localName || tr("打开本地文件"),
              hint: !localName ? tr("支持视频、光盘镜像和原盘文件夹。")
                : localFile ? "" : tr("可以直接播放，也可以选择要保存的视频。"),
              primaryAction: showPath ? playLocal : openLocal,
              more: <>
                {!showPath && <button type="button" onClick={() => setEnterPath(true)}>{tr("输入路径")}</button>}
                {!isWebUi && <button type="button" onClick={() => setSlotKind("psFiles")}>{tr("PlayStation 镜像")}</button>}
              </>,
            } : {
              title: discLabel || videoDiscName(currentDisc) || tr("影碟"),
              hint: discHint,
              primaryAction: playDisc,
            }}
            onDetectedAudioCd={(detectedDrive) => {
              setSlotKind("drive");
              setSelectedDrive(detectedDrive);
              chooseMode(detectedDrive, "cd");
            }}
          />
        </CaptureHintsActive.Provider>
      </div>

      {/* 2. 音乐 CD 一体化工作区（每台光驱独立挂载常驻保活实例） */}
      {visitedCdDrives.map((cdDrive) => {
        const isCurrentCd =
          slotKind === "drive" &&
          currentDrive === cdDrive &&
          currentMediaMode === "cd";
        return (
          <div
            key={cdDrive || "__empty_cd__"}
            className="bs-fit-pane"
            hidden={!isCurrentCd}
            aria-hidden={!isCurrentCd}
          >
            <CaptureHintsActive.Provider value={active && isCurrentCd}>
              <CdPanel fixedDrive={cdDrive} mediaRevision={mediaRevision[cdDrive] ?? 0}
                selfTestBusy={hardware.reports[cdDrive]?.test?.running} onGoToDeps={onGoToDeps} />
            </CaptureHintsActive.Provider>
          </div>
        );
      })}

      {/* 先放当前盘的操作，再展示这台设备的明细。切换工具时保留展开状态和已读规格。 */}
      {active && driveInfo && (
        <DriveOverview
          key={`${currentDrive}:${hardware.reports[currentDrive]?.generation}:${revision}`}
          drive={driveInfo}
          disc={currentDisc}
          hardware={hardware}
          busy={isCurrentProbing || !!trayAction || menuStartBusy || playbackSessionActive}
          refreshing={drivesBusy}
          onRefresh={() => void loadDrives("refresh", currentDrive)}
        />
      )}
    </div>
  );
}
