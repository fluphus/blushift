import { labels, tr } from "../i18n/text.ts";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { LIBMMBD_DEPLOY_GUIDE } from "../lib/aacs";
import { formatElapsedMs } from "../lib/bdrip";
import { deviceKey, driveTestOutcome } from "../lib/driveHardware";
import { useDriveReport, type DriveHardware } from "../hooks/useDriveHardware";
import { DriveButton } from "./DriveButton";
import { detectedPlayStation, mediaModeFor, type OpticalMediaMode } from "../lib/opticalMedia";
import { copyText } from "../lib/clipboard";
import {
  DISC_KIND_LABELS,
  formatBytes,
  formatDriveBadge,
  leaseKindLabel,
  formatHex,
  formatTime,
  isValidDriveId,
} from "../lib/format";
import {
  describeDriveModeError,
  describeScsiError,
  discCloseTray,
  discEjectTray,
  discLeaseSnapshot,
  discProbeDrive,
  driveModeApply,
  driveModeProbe,
  driveModeSettingsGet,
  driveModeSettingsSet,
  driveStandardInfo,
  makemkvCliRunCancel,
  scsiProbeDrive,
  toErrorMessage,
} from "../lib/ipc";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { describeMakemkvCliError } from "../lib/makemkv-cli";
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
  DiscKind,
  DriveLeaseDto,
  DriveModeApplyDto,
  DriveModePlanDto,
  DriveModeProbeDto,
  DriveModeSettingsDto,
  DriveModeSettingsUpdateDto,
  DriveModeSettingsViewDto,
  DrivePlaybackSpeed,
  DriveRipPureRead,
  DriveRipSpeed,
  DriveScenario,
  DriveSelfTestDto,
  DriveSpeedProfile,
  DriveStandardInfoDto,
  DriveSummary,
  ScsiDriveDto,
} from "../lib/types";
import { DriveHardwareBar, driveSdfAbilityLabel, hasDriveHardwareData } from "./DriveHardwareBar";
import { useDiscEventsContext } from "./DiscEventsProvider";
import { useGlobalTaskMonitor } from "./GlobalTaskMonitor";
import { useToast } from "./Toast";

export interface DriveWorkspacePanelProps {
  hardware: DriveHardware;
  /** 隐藏时不启动任何自动查询。 */
  active?: boolean;
  /**
   * 兼容旧接线保留：本页已不再直接启动播放（原「▶ 播放菜单」与「光盘」页主入口重复），
   * 播放/抓取/备份统一到「光盘」页；App 仍可传入该回调，本页不使用。
   */
  onPlaybackStarted?: (pid: number | null) => void;
  probe?: ProbeRow[] | null;
  onGoToDeps?: () => void;
  onGoToMedia?: (drive: string | null, mediaMode?: OpticalMediaMode, media?: DiscInfoDto) => void;
  /** 跳转到「高级」页（固件维护与专家工具已迁至该页）。 */
  onGoToAdvanced?: () => void;
}

interface DriveModeSettingsDraft {
  playbackSpeed: DrivePlaybackSpeed;
  ripSpeed: DriveRipSpeed;
  ripPureRead: DriveRipPureRead;
}

const PLAYBACK_KINDS: readonly DiscKind[] = ["dvd", "bluRay", "uhdBluRay"];

const IS_TAURI_RUNTIME =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

const SPEED_LABEL: Record<DriveSpeedProfile, string> = labels({
  quiet: "静音",
  performance: "性能",
});

const PURE_READ_LABEL: Record<DriveRipPureRead, string> = {
  off: "Off",
  master: "Master",
  perfect: "Perfect",
};

/** 托盘操作方向（弹/收）；null = 无进行中的托盘操作。 */
type TrayAction = "eject" | "close";

function describePlayBlock(params: {
  drives: DriveSummary[] | null;
  drivesBusy: boolean;
  drivesError: string | null;
  selected: string | null;
  disc: DiscInfoDto | null;
  discFromCache: boolean;
  lease: DriveLeaseDto | undefined;
}): string | null {
  const { drives, drivesBusy, drivesError, selected, disc, discFromCache, lease } = params;
  if (drivesError !== null) return tr("光驱列表未加载完成，请点击右上角「刷新光驱列表」重试。");
  if (drives === null && drivesBusy) return tr("正在扫描系统光驱设备…");
  if (drives !== null && drives.length === 0) return tr("当前未检测到物理或虚拟光驱。");
  if (selected === null) return tr("请在上方选择光驱。");
  if (lease !== undefined) {
    return tr("{0} 正在执行「{1}」（已持续 {2}s）。", formatDriveBadge(selected), lease.kindLabel, lease.heldForSeconds);
  }
  if (disc === null) return tr("点击「获取光驱信息」读取介质与规格。");
  if (discFromCache) return tr("显示上次识别结果。换盘后请重新获取光驱信息。");
  if (disc.driveLetter !== selected) return tr("光驱已切换，请重新获取光驱信息。");
  if (detectedPlayStation(disc)) return tr("已识别 PlayStation 光盘，可以开始备份。");
  if (disc.kind === "audioCd") {
    return tr("已识别音乐 CD，可以读取曲目。");
  }
  if (disc.kind === "blankMedia") return tr("当前为空白可写光盘，无可播放视频内容。");
  if (disc.kind === "data") return tr("数据光盘。可打开光盘页手动选择类型。");
  if (disc.kind === "unknown") {
    if (drives?.find((drive) => drive.drive === selected)?.mediaPresent === false) {
      return tr("空托盘，请放入光盘（放入后会自动识别）。");
    }
    return tr("未能识别有效视频光盘：{0}", disc.detail);
  }
  if (!PLAYBACK_KINDS.includes(disc.kind)) return tr("当前光盘不支持影碟菜单播放。");
  return null;
}

function describePureRead(settings: DriveModeSettingsViewDto): string {
  const pr = settings.pureRead;
  return [
    pr.modeName,
    pr.enabled ? tr("已启用") : tr("未启用"),
    formatHex(pr.modeValue, 4),
    pr.initialized ? null : tr("未初始化"),
  ]
    .filter((x): x is string => x !== null)
    .join(" · ");
}

function describePlanShort(plan: DriveModePlanDto): string {
  const speed = tr("{0}档（临时）", SPEED_LABEL[plan.speedProfile]);
  if (plan.pureRead === null) {
    return plan.scenario === "playback"
      ? tr("{0} · 保持 PureRead", speed)
      : tr("{0} · PureRead Off（不写 NV）", speed);
  }
  return tr("{0} + PureRead {1}（写 NV）", speed, PURE_READ_LABEL[plan.pureRead]);
}

function selfTestCopyPayload(dto: DriveSelfTestDto): string {
  const hexByte = (value: number) => `0x${value.toString(16).toUpperCase().padStart(2, "0")}`;
  const lines = [
    tr("驱动器自检（SCSI SEND DIAGNOSTIC） {0}", formatDriveBadge(dto.drive)),
    `status=${dto.status} (${dto.statusLabel})`,
    `supported=${dto.supported === null ? tr("未判定") : String(dto.supported)}`,
    `senseKey=${dto.senseKey === null ? "null" : hexByte(dto.senseKey)}`,
    `senseCode=${dto.senseCode ?? "null"}`,
    `scsiStatus=${dto.scsiStatus === null ? "null" : hexByte(dto.scsiStatus)}`,
    `elapsedMs=${dto.elapsedMs} / timeoutSeconds=${dto.timeoutSeconds}`,
    `message=${dto.message}`,
    `inquiry=${dto.inquiry === null ? "null" : `${dto.inquiry.vendor} ${dto.inquiry.model} ${dto.inquiry.revision} (isOptical=${dto.inquiry.isOptical})`}`,
    `sendDiagnosticCdb=${dto.raw.sendDiagnosticCdb}`,
    `inquiryHex=${dto.raw.inquiryHex}`,
    `sendDiagnosticSenseHex=${dto.raw.sendDiagnosticSenseHex ?? "null"}`,
    `requestSenseHex=${dto.raw.requestSenseHex ?? "null"}`,
    `error=${dto.error === null ? "null" : `${dto.error.code}: ${dto.error.message}${dto.error.detail ? ` (${dto.error.detail})` : ""}`}`,
  ];
  for (const n of dto.notes) lines.push(`note[${n.code}]=${n.message}`);
  return lines.join("\n");
}

/* ─── 「获取光驱信息」批量读取（所有接入光驱）─── */

/** 单盘读取的固定只读阶段顺序（不读盘片扇区数据、不写 NV/固件）。 */
type HardwareReadPhase = "probe" | "scsi" | "standard" | "libre";

const HARDWARE_PHASE_LABEL: Record<HardwareReadPhase, string> = labels({
  probe: "盘片识别",
  scsi: "SCSI 身份",
  standard: "SCSI/MKB/UDF 规格",
  libre: "MakeMKV LibreDrive",
});

interface HardwareBatchState {
  running: boolean;
  batchId: number;
  /** 本批目标盘数（刷新后的光驱列表）。 */
  total: number;
  /** 至少走完全部阶段且无失败的盘数。 */
  finished: number;
  /** 因同盘租约占用而中途跳过的盘数（已读到的字段保留）。 */
  skipped: number;
  /** 有阶段失败的盘数（其它盘不受阻断）。 */
  failed: number;
  /** 读取中途从驱动列表消失、结果已丢弃的盘数。 */
  dropped: number;
  currentDrive: string | null;
  currentIndex: number;
  currentPhase: HardwareReadPhase | null;
  skippedDrives: string[];
  failedDrives: string[];
  droppedDrives: string[];
  message: string | null;
  startedAt: Date;
  finishedAt: Date | null;
}

/** 阶段开始前的盘级门禁结果：`null` = 可读；`missing` = 盘已消失；`lease` = 同盘租约占用。 */
type DriveGate = { kind: "missing" } | { kind: "lease"; holder: string } | null;

type PhaseResult<T> =
  | { status: "ok"; value: T }
  | { status: "lease"; holder: string }
  | { status: "failed"; message: string }
  | { status: "dropped" };

type DriveReadOutcome =
  | { outcome: "done" }
  | { outcome: "skipped"; reason: string }
  | { outcome: "failed"; failures: string[] }
  | { outcome: "dropped" };

function omitDriveKey<T>(record: Record<string, T>, letter: string): Record<string, T> {
  if (!(letter in record)) return record;
  const next = { ...record };
  delete next[letter];
  return next;
}

/** 驱动列表变化时批量剪枝：已不存在的盘不允许保留任何死缓存。 */
function pruneMissingDriveKeys<T>(
  record: Record<string, T>,
  present: ReadonlySet<string>,
): Record<string, T> {
  const keys = Object.keys(record);
  if (keys.length === 0 || keys.every((key) => present.has(key))) return record;
  const next: Record<string, T> = {};
  for (const key of keys) {
    if (present.has(key)) next[key] = record[key];
  }
  return next;
}

/** 批量进度/结果文案：进行中「正在读取 F: (1/2) · 阶段」，结束「完成 N/M，跳过 K」。 */
function describeHardwareBatch(batch: HardwareBatchState | null): string | null {
  if (batch === null) return null;
  if (batch.running) {
    if (batch.currentDrive !== null) {
      const phase =
        batch.currentPhase !== null ? ` · ${HARDWARE_PHASE_LABEL[batch.currentPhase]}` : "";
      return tr("正在读取 {0} ({1}/{2}){3}", formatDriveBadge(batch.currentDrive), batch.currentIndex, batch.total, phase);
    }
    return tr("正在刷新光驱列表…");
  }
  if (batch.total === 0) return tr("未检测到可用光驱");
  const parts = [tr("完成 {0}/{1}，跳过 {2}", batch.finished, batch.total, batch.skipped)];
  if (batch.failed > 0) parts.push(tr("失败 {0}（{1}）", batch.failed, batch.failedDrives.join("、")));
  if (batch.skippedDrives.length > 0) parts.push(tr("占用中：{0}", batch.skippedDrives.join("、")));
  if (batch.dropped > 0) parts.push(tr("光驱已移除：{0}", batch.droppedDrives.join("、")));
  if (batch.message !== null) parts.push(batch.message);
  return parts.join(" · ");
}

function FlatCopyBtn({ text, label = tr("复制") }: { text: string; label?: string }) {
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
      className="bs-deck-btn bs-deck-btn-xs"
      onClick={(e) => {
        e.stopPropagation();
        void copyText(text).then((ok) => {
          if (!ok) return;
          setCopied(true);
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => setCopied(false), 1500);
        });
      }}
    >
      {copied ? tr("已复制") : label}
    </button>
  );
}

function FlatErrorStrip({
  title,
  message,
  hint,
  onDismiss,
}: {
  title: string;
  message: string;
  hint?: string | null;
  onDismiss?: () => void;
}) {
  const fullText = hint ? tr("{0}\n{1}\n提示：{2}", title, message, hint) : `${title}\n${message}`;
  return (
    <div className="bs-error-strip" role="alert">
      <div className="bs-error-strip-main">
        <span className="bs-error-strip-title">{title}</span>
        <code className="bs-error-strip-code">{message}</code>
        {hint && <span className="bs-error-strip-hint">{hint}</span>}
      </div>
      <div className="bs-error-strip-actions">
        <FlatCopyBtn text={fullText} label={tr("复制原文")} />
        {onDismiss !== undefined && (
          <button
            type="button"
            className="icon-close"
            aria-label={tr("关闭错误提示")}
            onClick={onDismiss}
          >
            ×
          </button>
        )}
      </div>
    </div>
  );
}

function SpecRow({
  label,
  value,
  mono = false,
  dim = false,
}: {
  label: string;
  value: string;
  mono?: boolean;
  dim?: boolean;
}) {
  return (
    <div className="bs-spec-row">
      <dt className="bs-spec-key">{label}</dt>
      <dd className={`bs-spec-val${mono ? " mono" : ""}${dim ? " is-dim" : ""}`}>{value}</dd>
    </div>
  );
}

export function DriveWorkspacePanel({
  active = true,
  hardware,
  probe = null,
  onGoToDeps,
  onGoToMedia,
  onGoToAdvanced,
}: DriveWorkspacePanelProps) {
  const toast = useToast();
  const {
    can: hostCan,
    reason: hostReason,
  } = useHostCapabilities();
  const {
    latest: discEvent,
    listenError: discEventsError,
    dismissListenError: dismissDiscEventsError,
  } = useDiscEventsContext();
  const { leasesByDrive, activeRips, beginLocalProbe } = useGlobalTaskMonitor();

  const { read, scan, loadDrives, drivesBusy, drivesError, setDrivesError } = hardware;
  const drives = scan?.drives ?? null;
  /**
   * D12：本页不再保留「当前光驱」副本——与光盘页/CD 页/高级页订阅同一个 store
   * （localStorage + useSyncExternalStore）。切页 keep-alive 期间选择不变；硬件页切换
   * 光驱后，其它页看到同一当前光驱。仅同步盘符，不自动探测/UAC/挂载。
   */
  const selected = useSelectedDrive();

  // ─── 按盘隔离状态表 ──────────────────────────────────────────────────────
  const [discByDrive, setDiscByDrive] = useState<Record<string, DiscInfoDto>>(() => ({
    ...discProbeCache.byDrive,
  }));
  const [cachedFlagByDrive, setCachedFlagByDrive] = useState<Record<string, boolean>>(() => {
    const flags: Record<string, boolean> = {};
    for (const k of Object.keys(discProbeCache.byDrive)) flags[k] = true;
    return flags;
  });
  const [probeAtByDrive, setProbeAtByDrive] = useState<Record<string, Date>>(() => {
    // D12：当前盘符来自全局 store（不再是 discProbeCache.selected）；探测时间仍复用只读缓存。
    const initial = getSelectedDrive();
    return initial !== null && discProbeCache.at !== null ? { [initial]: discProbeCache.at } : {};
  });
  const [probingByDrive, setProbingByDrive] = useState<Record<string, boolean>>({});
  const [probeErrorByDrive, setProbeErrorByDrive] = useState<Record<string, string>>({});
  const [scsiByDrive, setScsiByDrive] = useState<Record<string, ScsiDriveDto>>({});
  const [scsiErrorByDrive, setScsiErrorByDrive] = useState<Record<string, string>>({});

  const [libreRunningDrive, setLibreRunningDrive] = useState<string | null>(null);
  const [libreCancelBusy, setLibreCancelBusy] = useState(false);

  const [standardByDrive, setStandardByDrive] = useState<Record<string, DriveStandardInfoDto>>({});
  const [standardBusyByDrive, setStandardBusyByDrive] = useState<Record<string, boolean>>({});
  const [standardErrorByDrive, setStandardErrorByDrive] = useState<Record<string, string>>({});
  /** 「获取光驱信息」批量状态（全局单飞）。 */
  const [hardwareBatch, setHardwareBatch] = useState<HardwareBatchState | null>(null);

  /** 手动托盘操作（弹/收）进行中；**只有用户点击按钮才会写入，绝不自动触发**。 */
  const [trayAction, setTrayAction] = useState<TrayAction | null>(null);

  const mountedRef = useRef(true);
  const handledDiscEventSeqRef = useRef(-1);
  /** 硬件批量读取的全局单飞标记（同一时刻只允许一个批量任务）。 */
  const hardwareBatchRunningRef = useRef(false);
  /** 批次 generation：新批次开始时递增，旧批次的迟到结果全部作废。 */
  const hardwareBatchIdRef = useRef(0);
  /** 每盘读取 seq token：同一盘的新读取会作废旧读取，旧结果不得覆盖新结果。 */
  const hardwareSeqByDriveRef = useRef<Record<string, number>>({});
  /** 最近一次已知光驱列表（阶段门禁用同步快照，避免读 state 的闭包滞后）。 */
  const drivesRef = useRef<DriveSummary[] | null>(null);
  const leasesByDriveRef = useRef(leasesByDrive);
  leasesByDriveRef.current = leasesByDrive;
  const activeRipsRef = useRef(activeRips);
  activeRipsRef.current = activeRips;
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // R87：只读探测摘要（按盘）跨页缓存；当前盘符不再写入缓存（D12 唯一来源 = selectedDrive store）。
  useEffect(() => {
    discProbeCache.byDrive = discByDrive;
    discProbeCache.last = selected !== null ? (discByDrive[selected] ?? null) : null;
    discProbeCache.at = selected !== null ? (probeAtByDrive[selected] ?? null) : null;
  }, [discByDrive, probeAtByDrive, selected]);

  /** 驱动列表收敛：已消失的盘符从所有按盘状态中剪除（不保留死缓存）。 */
  const applyDrivePresence = useCallback((list: DriveSummary[]) => {
    if (drivesRef.current === list) return;
    const present = new Set(list.map((item) => item.drive));
    for (const old of drivesRef.current ?? []) {
      const next = list.find((item) => item.drive === old.drive);
      if (next && deviceKey(next) === deviceKey(old)) continue;
      present.delete(old.drive);
      hardwareSeqByDriveRef.current[old.drive] = (hardwareSeqByDriveRef.current[old.drive] ?? 0) + 1;
    }
    drivesRef.current = list;
    setDiscByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setCachedFlagByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setProbeAtByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setProbingByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setProbeErrorByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setScsiByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setScsiErrorByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setStandardByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setStandardBusyByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setStandardErrorByDrive((prev) => pruneMissingDriveKeys(prev, present));
    setLibreRunningDrive((current) => (current !== null && !present.has(current) ? null : current));
  }, []);

  useLayoutEffect(() => {
    if (drives) applyDrivePresence(drives);
  }, [applyDrivePresence, drives]);

  /** 弹出盘：作废该盘在途读取并清掉全部按盘状态（旧结果不得再写入）。 */
  const forgetDriveState = useCallback((letter: string) => {
    setDiscByDrive((prev) => omitDriveKey(prev, letter));
    setCachedFlagByDrive((prev) => omitDriveKey(prev, letter));
    setProbeAtByDrive((prev) => omitDriveKey(prev, letter));
    setProbingByDrive((prev) => omitDriveKey(prev, letter));
    setProbeErrorByDrive((prev) => omitDriveKey(prev, letter));
    setScsiByDrive((prev) => omitDriveKey(prev, letter));
    setScsiErrorByDrive((prev) => omitDriveKey(prev, letter));
    setStandardByDrive((prev) => omitDriveKey(prev, letter));
    setStandardBusyByDrive((prev) => omitDriveKey(prev, letter));
    setStandardErrorByDrive((prev) => omitDriveKey(prev, letter));
    setLibreRunningDrive((current) => (current === letter ? null : current));
  }, []);

  useEffect(() => {
    if (active) void loadDrives();
  }, [active, loadDrives]);

  /**
   * 阶段门禁使用的**最新**租约快照（`disc_lease_snapshot` 纯内存、不访问设备）。
   *
   * 为什么不用 context 里 2s 轮询的 `leasesByDrive`：本页自己的 `disc_probe_drive` /
   * `scsi_probe_drive` / `drive_standard_info` 会在设备访问期间短暂持有该盘 `probe` 租约，
   * 轮询快照可能刚好抓到“自己的租约”并一直保留到下一轮，导致批量读取把自己的盘误判为占用。
   * 这里在每个阶段开始前（本页上一阶段已结束、租约已释放）取一次实时快照，读失败才退回
   * context 快照（保守：有租约就跳过，绝不抢盘）。
   */
  const fetchLeaseHolder = useCallback(async (letter: string): Promise<DriveLeaseDto | null> => {
    try {
      const snapshot = await discLeaseSnapshot();
      return snapshot.find((lease) => lease.drive === letter) ?? null;
    } catch {
      return leasesByDriveRef.current.get(letter) ?? null;
    }
  }, []);

  /** 盘级门禁：驱动列表是否仍包含该盘；是否有播放/抓取/备份/探测租约（含活动抓取兜底）。 */
  const checkHardwareGate = useCallback(
    async (letter: string): Promise<DriveGate> => {
      const listed = drivesRef.current?.some((item) => item.drive === letter) ?? false;
      if (!listed) return { kind: "missing" };
      const lease = await fetchLeaseHolder(letter);
      if (lease !== null) return { kind: "lease", holder: leaseKindLabel(lease.kind) };
      const rip = activeRipsRef.current.find((item) => item.drive === letter);
      if (rip !== undefined) return { kind: "lease", holder: rip.kindLabel };
      return null;
    },
    [fetchLeaseHolder],
  );

  /**
   * 读取单盘全部硬件信息（固定顺序：盘片 → SCSI 身份 → 标准规格 → MakeMKV SDF）。
   *
   * 多驱竞态处理：
   * 1) 每盘 seq token：本函数只认自己这次的 token；迟到/被更新批次取代的旧结果直接丢弃；
   * 2) 每个阶段开始前重新检查：盘仍在驱动列表 + 该盘无播放/抓取/探测租约，有租约即跳过该盘
   *    剩余阶段（已读到的字段保留，租约释放后重试即可）；读取完成后再确认盘未消失；
   * 3) 阶段失败只写该盘错误、继续后面的阶段与其它盘（单盘失败不阻塞批量）。
   */
  const readDriveHardware = useCallback(
    async (
      letter: string,
      batchId: number,
    ): Promise<DriveReadOutcome> => {
      const nextSeq = (hardwareSeqByDriveRef.current[letter] ?? 0) + 1;
      hardwareSeqByDriveRef.current[letter] = nextSeq;
      const isLatest = () =>
        mountedRef.current &&
        hardwareBatchIdRef.current === batchId &&
        hardwareSeqByDriveRef.current[letter] === nextSeq;
      const stillListed = () =>
        drivesRef.current?.some((item) => item.drive === letter) ?? false;
      const failures: string[] = [];

      const notePhase = (phase: HardwareReadPhase) => {
        setHardwareBatch((prev) =>
          prev !== null && prev.batchId === batchId ? { ...prev, currentPhase: phase } : prev,
        );
      };

      async function runPhase<T>(
        phase: HardwareReadPhase,
        read: () => Promise<T>,
      ): Promise<PhaseResult<T>> {
        if (!isLatest()) return { status: "dropped" };
        if (!stillListed()) return { status: "dropped" };
        const gate = await checkHardwareGate(letter);
        if (!isLatest()) return { status: "dropped" };
        if (!stillListed()) return { status: "dropped" };
        if (gate !== null) {
          return gate.kind === "missing"
            ? { status: "dropped" }
            : { status: "lease", holder: gate.holder };
        }
        notePhase(phase);
        try {
          const value = await read();
          // 迟到结果（新批次/组件卸载/盘已拔出）一律丢弃，不写死缓存。
          if (!isLatest() || !stillListed()) return { status: "dropped" };
          return { status: "ok", value };
        } catch (error) {
          // 读取期间盘被拔掉/批次被取代：按“丢弃”处理，错误也不写死到按盘状态。
          if (!isLatest() || !stillListed()) return { status: "dropped" };
          return { status: "failed", message: toErrorMessage(error) };
        }
      }

      const discOutcome = await runPhase("probe", async () => {
        setProbingByDrive((map) => ({ ...map, [letter]: true }));
        try {
          return await discProbeDrive(letter, true);
        } finally {
          if (mountedRef.current) setProbingByDrive((map) => omitDriveKey(map, letter));
        }
      });
      if (discOutcome.status === "lease") return { outcome: "skipped", reason: discOutcome.holder };
      if (discOutcome.status === "dropped") return { outcome: "dropped" };
      if (discOutcome.status === "failed") {
        failures.push(tr("盘片识别"));
        setProbeErrorByDrive((map) => ({ ...map, [letter]: discOutcome.message }));
      } else {
        setDiscByDrive((map) => ({ ...map, [letter]: discOutcome.value }));
        setCachedFlagByDrive((map) => ({ ...map, [letter]: false }));
        setProbeAtByDrive((map) => ({ ...map, [letter]: new Date() }));
        setProbeErrorByDrive((map) => omitDriveKey(map, letter));
        setScsiErrorByDrive((map) => omitDriveKey(map, letter));
      }

      // ── 阶段 2/4：SCSI 身份（需管理员；未授权属正常降级，按盘归属错误）──
      const scsiOutcome = await runPhase("scsi", () => scsiProbeDrive(letter));
      if (scsiOutcome.status === "lease") return { outcome: "skipped", reason: scsiOutcome.holder };
      if (scsiOutcome.status === "dropped") return { outcome: "dropped" };
      if (scsiOutcome.status === "failed") {
        failures.push(tr("SCSI 身份"));
        setScsiErrorByDrive((map) => ({ ...map, [letter]: scsiOutcome.message }));
      } else {
        setScsiByDrive((map) => ({ ...map, [letter]: scsiOutcome.value }));
        setScsiErrorByDrive((map) => omitDriveKey(map, letter));
      }

      // ── 阶段 3/4：标准 SCSI/MKB/UDF 规格 ──
      const standardOutcome = await runPhase("standard", async () => {
        setStandardBusyByDrive((map) => ({ ...map, [letter]: true }));
        try {
          return await driveStandardInfo(letter);
        } finally {
          if (mountedRef.current) setStandardBusyByDrive((map) => omitDriveKey(map, letter));
        }
      });
      if (standardOutcome.status === "lease") return { outcome: "skipped", reason: standardOutcome.holder };
      if (standardOutcome.status === "dropped") return { outcome: "dropped" };
      if (standardOutcome.status === "failed") {
        failures.push(tr("标准规格"));
        setStandardErrorByDrive((map) => ({ ...map, [letter]: standardOutcome.message }));
      } else {
        const dto = standardOutcome.value;
        setStandardByDrive((map) => ({ ...map, [letter]: dto }));
        setStandardErrorByDrive((map) => omitDriveKey(map, letter));
        // 后端在探测中途遇到同盘租约冲突时不 reject，而是把 scsiError 标成 DRIVE_BUSY；
        // 此时必须跳过该盘剩余阶段（不再发起 MakeMKV 读取），租约释放后可重试。
        if (dto.scsiError !== null && dto.scsiError.code === "DRIVE_BUSY") {
          return { outcome: "skipped", reason: tr("读取中（光驱忙）") };
        }
      }

      // ── 阶段 4/4：MakeMKV f -l + f --info（LibreDrive/SDF；共用 CLI 单槽位）──
      const libreOutcome = await runPhase("libre", async () => {
        setLibreRunningDrive(letter);
        try {
          const error = await read(letter, false);
          if (error) throw new Error(error);
        } finally {
          if (mountedRef.current) {
            setLibreRunningDrive((current) => (current === letter ? null : current));
          }
        }
      });
      if (libreOutcome.status === "lease") return { outcome: "skipped", reason: libreOutcome.holder };
      if (libreOutcome.status === "dropped") return { outcome: "dropped" };
      if (libreOutcome.status === "failed") {
        failures.push("LibreDrive");
      }

      return failures.length > 0 ? { outcome: "failed", failures } : { outcome: "done" };
    },
    [checkHardwareGate, read],
  );

  /**
   * 手动读取所有光驱的完整规格。
   *
   * 流程：先刷新 `disc_list_drives` → 对列表内**所有**光驱按固定 4 阶段只读读取。
   */
  const runHardwareBatch = useCallback(
    async () => {
      if (!IS_TAURI_RUNTIME || hardwareBatchRunningRef.current) return;
      hardwareBatchRunningRef.current = true;
      const batchId = hardwareBatchIdRef.current + 1;
      hardwareBatchIdRef.current = batchId;
      const isBatchLatest = () => mountedRef.current && hardwareBatchIdRef.current === batchId;
      const endLocalProbe = beginLocalProbe();
      const startedAt = new Date();
      let total = 0;
      let finished = 0;
      let skipped = 0;
      let failed = 0;
      let dropped = 0;
      const skippedDrives: string[] = [];
      const failedDrives: string[] = [];
      const droppedDrives: string[] = [];
      const update = (patch: Partial<HardwareBatchState>) => {
        setHardwareBatch((prev) =>
          prev !== null && prev.batchId === batchId ? { ...prev, ...patch } : prev,
        );
      };
      setHardwareBatch({
        running: true,
        batchId,
        total: 0,
        finished: 0,
        skipped: 0,
        failed: 0,
        dropped: 0,
        currentDrive: null,
        currentIndex: 0,
        currentPhase: null,
        skippedDrives: [],
        failedDrives: [],
        droppedDrives: [],
        message: tr("正在刷新光驱列表…"),
        startedAt,
        finishedAt: null,
      });

      try {
        let list: DriveSummary[] = [];
        try {
          const current = await loadDrives("batch");
          if (!current) {
            update({ message: tr("设备列表已变化，请重新获取光驱信息。") });
            return;
          }
          list = current;
        } catch (error) {
          if (isBatchLatest()) {
            const message = toErrorMessage(error);
            update({ message: tr("刷新光驱列表失败：{0}", message) });
            toast.pushError(tr("获取光驱信息失败：光驱列表刷新失败"), error, undefined, "user");
          }
          return;
        }
        if (!isBatchLatest()) return;
        applyDrivePresence(list);

        const targets = list.map((item) => item.drive).filter(isValidDriveId);
        total = targets.length;
        update({ total, message: targets.length === 0 ? tr("未检测到可用光驱") : null });
        for (let index = 0; index < targets.length; index += 1) {
          if (!isBatchLatest()) return;
          const letter = targets[index];
          update({ currentDrive: letter, currentIndex: index + 1, currentPhase: null });
          const result = await readDriveHardware(letter, batchId);
          if (!isBatchLatest()) return;
          if (result.outcome === "done") {
            finished += 1;
          } else if (result.outcome === "skipped") {
            skipped += 1;
            skippedDrives.push(`${formatDriveBadge(letter)}（${result.reason}）`);
          } else if (result.outcome === "failed") {
            failed += 1;
            failedDrives.push(`${formatDriveBadge(letter)}（${result.failures.join("、")}）`);
          } else {
            dropped += 1;
            droppedDrives.push(formatDriveBadge(letter));
          }
          update({
            finished,
            skipped,
            failed,
            dropped,
            skippedDrives: [...skippedDrives],
            failedDrives: [...failedDrives],
            droppedDrives: [...droppedDrives],
          });
        }
      } finally {
        endLocalProbe();
        // 批量结束后对账列表：中途拔出/新增的盘不保留旧结果（删除由 applyDrivePresence 完成）。
        try {
          const finalList = await loadDrives("batch");
          if (finalList && isBatchLatest()) {
            applyDrivePresence(finalList);
          }
        } catch {
          // 对账失败不影响已读结果（错误已在按盘状态中归属）。
        }
        hardwareBatchRunningRef.current = false;
        if (isBatchLatest()) {
          const finishedAt = new Date();
          const summaryState: HardwareBatchState = {
            running: false,
            batchId,
            total,
            finished,
            skipped,
            failed,
            dropped,
            currentDrive: null,
            currentIndex: 0,
            currentPhase: null,
            skippedDrives: [...skippedDrives],
            failedDrives: [...failedDrives],
            droppedDrives: [...droppedDrives],
            message: null,
            startedAt,
            finishedAt,
          };
          const summary = describeHardwareBatch(summaryState);
          update({ running: false, finishedAt, currentDrive: null, currentIndex: 0, currentPhase: null });
          if (total === 0) {
            toast.push({
              source: "user",
              kind: "warn",
              title: tr("获取光驱信息：未检测到可用光驱"),
              message: tr("已刷新光驱列表；接入光驱后可再次点击「获取光驱信息」。"),
            });
          } else {
            toast.push({
              source: "user",
              kind: failed + skipped + dropped > 0 ? "warn" : "success",
              title: tr("获取光驱信息完成"),
              message: summary ?? tr("完成 {0}/{1}，跳过 {2}", finished, total, skipped),
            });
          }
        }
      }
    },
    [applyDrivePresence, beginLocalProbe, loadDrives, readDriveHardware, toast],
  );

  useEffect(() => {
    if (discEvent === null || discEvent.seq === handledDiscEventSeqRef.current) return;
    handledDiscEventSeqRef.current = discEvent.seq;
    const ev = discEvent.event;
    const letter = ev.drive;
    if (!isValidDriveId(letter)) return;

    // 换盘作废盘片信息。标准规格会启动提权助手，必须由用户主动读取。
    if (ev.kind === "inserted" || ev.kind === "ejected") {
      hardwareSeqByDriveRef.current[letter] = (hardwareSeqByDriveRef.current[letter] ?? 0) + 1;
      forgetDriveState(letter);
    }
    // OpticalHub 在收到同一事件时已刷新共享列表。
  }, [discEvent, forgetDriveState]);

  const libmmbd = libmmbdAvailability(probe);
  const libmmbdReady = libmmbd !== null && libmmbd.state === "ok";

  const cancelLibreDrive = useCallback(async () => {
    setLibreCancelBusy(true);
    try {
      await makemkvCliRunCancel(null);
    } catch (err) {
      toast.pushError(tr("取消读取失败"), err, undefined, "user");
    } finally {
      if (mountedRef.current) setLibreCancelBusy(false);
    }
  }, [toast]);

  // ─── 当前选中光驱状态派生 ────────────────────────────────────────────────
  const selectedDrive = drives?.find((d) => d.drive === selected) ?? null;
  const selectedLease = selected !== null ? leasesByDrive.get(selected) : undefined;
  const selectedRip = selected !== null ? activeRips.find((r) => r.drive === selected) : undefined;
  const disc = selected !== null ? (discByDrive[selected] ?? null) : null;
  const discFromCache = selected !== null ? Boolean(cachedFlagByDrive[selected]) : false;
  const liveDisc = !discFromCache && disc?.driveLetter === selected ? disc : undefined;
  const mediaMode = mediaModeFor(liveDisc, undefined, selectedRip?.kind);
  const probeAt = selected !== null ? (probeAtByDrive[selected] ?? null) : null;
  const probeBusy = selected !== null ? Boolean(probingByDrive[selected]) : false;
  const probeError = selected !== null ? (probeErrorByDrive[selected] ?? null) : null;
  const scsi = selected !== null ? (scsiByDrive[selected] ?? null) : null;
  const scsiError = selected !== null ? (scsiErrorByDrive[selected] ?? null) : null;

  const standard = selected !== null ? (standardByDrive[selected] ?? null) : null;
  const standardBusy = selected !== null ? Boolean(standardBusyByDrive[selected]) : false;
  const standardError = selected !== null ? (standardErrorByDrive[selected] ?? null) : null;

  /**
   * 手动弹出/收回托盘（**仅用户点击触发**；不在挂载/刷新/插盘事件里自动执行）。
   *
   * - 与其它设备命令同门禁：未选盘 / 本盘有租约（播放/抓取/探测）/ 宿主不支持 → 不发送；
   * - 成功/失败都 toast；成功后刷新光驱列表（不自动探测/UAC）；
   * - WebUI 写确认头由浏览器桥统一处理，前端仍只调用同一 IPC。
   */
  const runTrayAction = useCallback(
    async (action: TrayAction) => {
      if (selected === null || trayAction !== null || selectedLease !== undefined) return;
      setTrayAction(action);
      try {
        const message =
          action === "eject" ? await discEjectTray(selected) : await discCloseTray(selected);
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
    [loadDrives, selected, selectedLease, toast, trayAction],
  );

  const trayBusyReason = trayAction !== null ? tr("托盘操作进行中…") : null;
  const trayLeaseReason =
    selectedLease !== undefined
      ? tr("光驱正被「{0}」占用，请等待其结束", selectedLease.kindLabel)
      : null;
  const ejectBlockedReason =
    selected === null
      ? tr("请先选择光驱")
      : (trayLeaseReason ??
        (hostCan("disc_eject_tray")
          ? trayBusyReason
          : (hostReason("disc_eject_tray") ?? tr("当前环境不支持弹出托盘"))));
  const closeBlockedReason =
    selected === null
      ? tr("请先选择光驱")
      : (trayLeaseReason ??
        (hostCan("disc_close_tray")
          ? trayBusyReason
          : (hostReason("disc_close_tray") ?? tr("当前环境不支持收回托盘"))));

  const playBlock = describePlayBlock({
    drives,
    drivesBusy,
    drivesError,
    selected,
    disc,
    discFromCache,
    lease: selectedLease,
  });

  const showLibmmbdGuide =
    disc !== null && (disc.kind === "uhdBluRay" || disc.kind === "bluRay") && !libmmbdReady;

  const hardwareBatchRunning = hardwareBatch?.running ?? false;
  const hardwareBatchLine = describeHardwareBatch(hardwareBatch);
  const { report, reading: libreBusyHere } = useDriveReport(
    hardware, selectedDrive ?? undefined, active, drivesBusy || hardwareBatchRunning || !!trayAction,
  );
  const libre = report?.libre ?? null;
  const libreError = report?.error ?? null;
  const hardwareHasData = !!selectedDrive?.identity || hasDriveHardwareData(disc, scsi, libre, standard);

  return (
    <div className="bs-fit-page bs-workbench">
      {/* ─── 固定顶部：光驱舱位选择 + 紧凑探测与直达操作栏（不占高屏） ─── */}
      <section className="bs-command-deck" aria-label={tr("系统光驱舱位与操作栏")}>
        <div className="bs-bay-bar">
          <div className="bs-bay-list" role="group" aria-label={tr("选择光驱")}>
            {drives === null && drivesBusy && (
              <div className="bs-bay-placeholder">{tr("正在扫描光驱…")}</div>
            )}
            {drives !== null && drives.length === 0 && (
              <div className="bs-bay-placeholder">{tr("未检测到物理或虚拟光驱")}</div>
            )}
            {drives?.map((item) => (
              <DriveButton
                key={item.drive}
                drive={item}
                selected={selected === item.drive}
                media={discByDrive[item.drive]}
                probing={Boolean(probingByDrive[item.drive])}
                activity={activeRips.find((job) => job.drive === item.drive) ?? leasesByDrive.get(item.drive)}
                onSelect={() => {
                  setSelectedDrive(item.drive);
                  if (selected !== item.drive && !hardwareBatchRunning) void loadDrives();
                }}
              />
            ))}
          </div>

          <div className="bs-bay-tools">
            <button
              type="button"
              className="btn primary"
              onClick={() => void runHardwareBatch()}
              disabled={drivesBusy || hardwareBatchRunning || hardware.reading !== null}
              title={tr("读取所有接入光驱的盘片与硬件规格，可能需要管理员权限")}
            >
              {hardwareBatchRunning ? tr("读取中…") : tr("获取光驱信息")}
            </button>
            {onGoToMedia !== undefined && (
              <button
                type="button"
                className="btn ghost"
                disabled={!selected}
                onClick={() => onGoToMedia(selected, selectedRip ? mediaMode : undefined, liveDisc)}
                title={tr("打开对应的媒体页面")}
              >
                {mediaMode === "ps" ? tr("打开 PlayStation 备份") : mediaMode === "cd" ? tr("打开音乐 CD") : mediaMode === "video" ? tr("打开影碟") : tr("打开光盘页")}
              </button>
            )}
            <button
              type="button"
              className="btn ghost"
              onClick={() => void loadDrives("refresh")}
              disabled={drivesBusy}
              title={tr("刷新光驱列表")}
            >
              {drivesBusy ? tr("扫描中…") : tr("刷新光驱列表")}
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={() => void runTrayAction("eject")}
              disabled={ejectBlockedReason !== null}
              title={
                ejectBlockedReason ??
                tr("弹出 {0} 托盘", formatDriveBadge(selected))
              }
            >
              {trayAction === "eject" ? tr("弹出中…") : tr("弹出托盘")}
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={() => void runTrayAction("close")}
              disabled={closeBlockedReason !== null}
              title={
                closeBlockedReason ??
                tr("收回 {0} 托盘（仅电动托盘）", formatDriveBadge(selected))
              }
            >
              {trayAction === "close" ? tr("收回中…") : tr("收回托盘")}
            </button>
          </div>
        </div>

        {/* 单行硬件与介质即时摘要 */}
        <div className="bs-command-row">
          <div className="bs-disc-summary-tags">
            {(probeBusy || standardBusy) && <span className="muted" role="status">{tr("正在识别…")}</span>}
            <strong>
              {selected !== null ? `${formatDriveBadge(selected)} ` : ""}
              {disc !== null
                ? disc.label !== ""
                  ? disc.label
                  : detectedPlayStation(disc)?.toUpperCase() ?? DISC_KIND_LABELS[disc.kind]
                : selectedDrive !== null
                  ? selectedDrive.label ?? (selectedDrive.ready ? tr("检测到介质") : tr("待放盘或识别"))
                  : tr("未选择光驱")}
            </strong>
            {disc !== null && disc.sizeBytes !== null && (
              <span className="mono muted">{formatBytes(disc.sizeBytes)}</span>
            )}
            {probeAt !== null && (
              <span className="muted">
                {discFromCache ? tr("缓存于 ") : tr("识别于 ")}
                {formatTime(probeAt)}
              </span>
            )}
            {selectedRip !== undefined ? (
              <span className="badge ok">
                {selectedRip.kindLabel} {selectedRip.percent.toFixed(1)}% · {selectedRip.rateDisplay.text}
              </span>
            ) : (
              playBlock !== null && <span className="muted">{playBlock}</span>
            )}
            {hardwareBatch !== null && hardwareBatch.total > 0 && (
              <span
                className={`badge ${hardwareBatch.failed + hardwareBatch.skipped + hardwareBatch.dropped > 0 ? "warn" : "neutral"}`}
                title={hardwareBatchLine ?? undefined}
              >
                {hardwareBatchRunning
                  ? hardwareBatchLine
                  : tr("硬件信息：完成 {0}/{1}，跳过 {2}", hardwareBatch.finished, hardwareBatch.total, hardwareBatch.skipped)}
              </span>
            )}
          </div>
        </div>

        {drivesError !== null && (
          <FlatErrorStrip
            title={tr("获取光驱列表失败")}
            message={drivesError}
            onDismiss={() => setDrivesError(null)}
          />
        )}
        {IS_TAURI_RUNTIME && discEventsError !== null && (
          <FlatErrorStrip
            title={tr("未能监听光盘插拔事件")}
            message={discEventsError}
            hint={tr("仍可手动刷新光驱并识别光盘。")}
            onDismiss={dismissDiscEventsError}
          />
        )}
        {probeError !== null && selected !== null && (
          <FlatErrorStrip
            title={tr("{0} 光盘识别失败", formatDriveBadge(selected))}
            message={probeError}
            onDismiss={() =>
              setProbeErrorByDrive((p) => {
                const n = { ...p };
                delete n[selected];
                return n;
              })
            }
          />
        )}
        {showLibmmbdGuide && (
          <div className="bs-notice-strip bs-notice-warn" role="note">
            <div className="bs-notice-text">
              <strong>{tr("加密蓝光 / UHD 播放需部署 LibMMBD：")}</strong>
              {libmmbd === null ? tr("尚未执行环境检测确认状态。") : `${libmmbd.detail}。`}
              {tr(LIBMMBD_DEPLOY_GUIDE)}
            </div>
            {onGoToDeps !== undefined && (
              <button type="button" className="bs-deck-btn bs-deck-btn-sm" onClick={onGoToDeps}>
                {tr("前往运行环境部署")}
              </button>
            )}
          </div>
        )}
      </section>

      {/* 仅保留批量读取与诊断，调校和自检随来源页的当前光驱显示。 */}
      <div className="bs-fit-split">
        <section className="bs-fit-pane bs-deck-pane" aria-label={tr("光驱硬件规格全览")}>
          <div className="bs-pane-scroll">
            {/* 与光驱首页复用设备详情，批量读取进度由上方工具栏显示。 */}
            <div className="card bs-hw-card">
              <div className="card-head">
                <h2 className="card-title">{tr("硬件信息")}</h2>
                <div className="bs-command-actions">
                  {libreBusyHere ? <span role="status" className="muted">{tr("正在读取 LibreDrive…")}</span>
                    : !standard && hardwareHasData && <span className="muted">{tr("— 表示未读取")}</span>}
                  {libreBusyHere && libreRunningDrive === selected && (
                    <button
                      type="button"
                      className="bs-deck-btn bs-deck-btn-sm"
                      onClick={() => void cancelLibreDrive()}
                      disabled={libreCancelBusy}
                    >
                      {libreCancelBusy ? tr("取消中…") : tr("取消 LibreDrive 读取")}
                    </button>
                  )}
                </div>
              </div>

              {selected === null ? (
                <p className="muted" style={{ margin: 0 }}>
                  {tr("未选择光驱，请在上方选择光驱或点击「刷新光驱列表」。")}
                </p>
              ) : (
                <>
                  {scsiError !== null && (
                    <FlatErrorStrip
                      title={tr("SCSI 身份读取需要管理员授权")}
                      message={scsiError}
                      hint={describeScsiError(scsiError)}
                      onDismiss={() =>
                        setScsiErrorByDrive((p) => {
                          const n = { ...p };
                          delete n[selected];
                          return n;
                        })
                      }
                    />
                  )}
                  {libreError !== null && (
                    <FlatErrorStrip
                      title={tr("LibreDrive 读取失败")}
                      message={libreError}
                      hint={describeMakemkvCliError(libreError)}
                    />
                  )}
                  {standardError !== null && (
                    <FlatErrorStrip
                      title={tr("SCSI/MKB/UDF 规格读取失败")}
                      message={standardError}
                      onDismiss={() =>
                        setStandardErrorByDrive((p) => {
                          const n = { ...p };
                          delete n[selected];
                          return n;
                        })
                      }
                    />
                  )}

                  {hardwareHasData ? (
                    <>
                      <DriveHardwareBar
                        drive={selected}
                        summary={selectedDrive ?? undefined}
                        disc={disc}
                        scsi={scsi}
                        libre={libre}
                        standard={standard}
                      />
                      {disc?.detail && <div className="hw-info-hint" role="note">{disc.detail}</div>}
                    </>
                  ) : (
                    <p className="muted" style={{ margin: 0 }}>
                      {tr("尚未读取硬件信息，请点击「获取光驱信息」。读取 SCSI 信息需要管理员权限。")}
                    </p>
                  )}

                  {(libre !== null || standard !== null) && (
                    <details className="bs-flat-details">
                      <summary>
                        <span>{tr("原始数据与诊断（SDF / SCSI HEX / 未获取原因）")}</span>
                        <FlatCopyBtn
                          text={[
                            libre !== null ? `=== f -l ===\n${libre.listRawText}\n\n=== f --info ===\n${libre.rawText}` : "",
                            standard !== null && standard.scsi !== null
                              ? [
                                  `INQUIRY: ${standard.scsi.raw.inquiryHex}`,
                                  `GET CONFIG: ${standard.scsi.raw.getConfigurationHex}`,
                                  `READ CAPACITY: ${standard.scsi.raw.readCapacityHex}`,
                                  `DISC INFO 0x00: ${standard.scsi.raw.discInformationHex}`,
                                  `AACS 0x010D: ${standard.scsi.raw.aacsFeatureHex}`,
                                ].join("\n")
                              : "",
                          ]
                            .filter((part) => part !== "")
                            .join("\n\n")}
                          label={tr("复制诊断原文")}
                        />
                      </summary>
                      <div className="bs-hw-diagnostics">
                        {libre !== null && (
                          <>
                            <div className="bs-section-tag">
                              LIBREDRIVE SDF · {driveSdfAbilityLabel(libre)}
                            </div>
                            <pre className="bs-raw-pre">
                              {libre.rawText !== "" ? libre.rawText : tr("（无 --info 输出）")}
                            </pre>
                          </>
                        )}
                        {standard !== null && standard.scsi !== null && (
                          <>
                            <div className="bs-section-tag">{tr("SCSI 原始响应 HEX")}</div>
                            <pre className="bs-raw-pre">
                              {[
                                `INQUIRY: ${standard.scsi.raw.inquiryHex}`,
                                `GET CONFIG: ${standard.scsi.raw.getConfigurationHex}`,
                                `READ CAPACITY: ${standard.scsi.raw.readCapacityHex}`,
                                `DISC INFO 0x00: ${standard.scsi.raw.discInformationHex}`,
                                `AACS 0x010D: ${standard.scsi.raw.aacsFeatureHex}`,
                              ].join("\n")}
                            </pre>
                          </>
                        )}
                        {standard !== null && standard.unknown.length > 0 && (
                          <>
                            <div className="bs-section-tag">
                              {tr("未获取的项目（{0}）", standard.unknown.length)}
                            </div>
                            <ul className="bs-compact-list">
                              {standard.unknown.map((u) => (
                                <li key={u.id}>
                                  <span>{u.label}</span>
                                  <span className="mono is-dim">{u.reason}</span>
                                </li>
                              ))}
                            </ul>
                          </>
                        )}
                      </div>
                    </details>
                  )}
                </>
              )}
            </div>
            <div className="bs-inline-bar">
              <span className="muted">{tr("固件刷写、MakeMKV 注册码与原始命令在「高级设置」中。")}</span>
              {onGoToAdvanced !== undefined && (
                <button
                  type="button"
                  className="bs-deck-btn bs-deck-btn-xs"
                  onClick={onGoToAdvanced}
                >
                  {tr("前往高级")}
                </button>
              )}
            </div>
          </div>
        </section>

      </div>
    </div>
  );
}

export function DriveSelfTestSummary({ result }: { result: DriveSelfTestDto }) {
  const { label, tone } = driveTestOutcome(result.status);
  return (
    <>
      <strong data-tone={tone} title={label}>{label}</strong>
      <span className="muted">{formatElapsedMs(result.elapsedMs)}</span>
    </>
  );
}

export function DriveSelfTestResult({ result }: { result: DriveSelfTestDto }) {
  const supported = result.supported === null ? tr("支持情况未判定") : result.supported ? tr("设备支持") : tr("设备不支持");
  return (
    <div className="drive-test-result">
      <div className="drive-test-line">
        <span className="muted">
          {supported} · {result.status} · Sense Key / Code {result.senseKey === null ? "—" : formatHex(result.senseKey, 2)} / {result.senseCode ?? "—"}
        </span>
        <FlatCopyBtn text={selfTestCopyPayload(result)} label={tr("复制诊断结果")} />
      </div>
      <p>{result.message}</p>
      {result.notes.map((note, index) => <p className="muted" key={index}>{note.message}</p>)}
      {result.error && <p role="alert">[{result.error.code}] {result.error.message} {result.error.detail}</p>}
    </div>
  );
}

function ModeChoice<T extends string>({ label, hint, options, value, disabled, onSelect }: {
  label: string;
  hint: string;
  options: readonly (readonly [T, string, boolean?])[];
  value: T;
  disabled: boolean;
  onSelect: (next: T) => void;
}) {
  return (
    <div className="bs-rocker-group">
      <div className="bs-rocker-label"><span>{label}</span><span className="bs-rocker-sub">{hint}</span></div>
      <div className={options.length === 3 ? "bs-rocker bs-rocker-3" : "bs-rocker"} role="group" aria-label={label}>
        {options.map(([id, name, unavailable]) => (
          <button type="button" key={id} aria-pressed={value === id}
            className={value === id ? "bs-rocker-seg is-on" : "bs-rocker-seg"}
            disabled={disabled || unavailable} onClick={() => onSelect(id)}>{name}</button>
        ))}
      </div>
    </div>
  );
}

const speedOptions = () => [["quiet", tr("静音")], ["performance", tr("性能")]] as const;
type ModeAction = "load" | "save" | "reset" | "probe" | DriveScenario;

/** 调用者用设备代次隔离读回值、草稿和本次写入授权。 */
export function PioneerSettings({ selected, blocked }: { selected: string; blocked: boolean }) {
  const toast = useToast();
  const { beginLocalProbe } = useGlobalTaskMonitor();
  const [settings, setSettings] = useState<DriveModeSettingsDto | null>(null);
  const [draft, setDraft] = useState<DriveModeSettingsDraft | null>(null);
  const [action, setAction] = useState<ModeAction | null>("load");
  const [error, setError] = useState<string | null>(null);
  const [modeProbed, setModeProbed] = useState<DriveModeProbeDto | null>(null);
  const [modeApplied, setModeApplied] = useState<DriveModeApplyDto | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  const mounted = useRef(false);
  const current = () => mounted.current && getSelectedDrive() === selected;
  const badge = formatDriveBadge(selected);
  const busy = action !== null;

  const loadSnapshot = useCallback((snap: DriveModeSettingsDto) => {
    setSettings(snap);
    setDraft({ playbackSpeed: snap.playbackSpeed, ripSpeed: snap.ripSpeed, ripPureRead: snap.ripPureRead });
    setConfirmed(false);
    setError(null);
  }, []);

  useEffect(() => {
    mounted.current = true;
    let disposed = false;
    void driveModeSettingsGet().then(
      (snap) => { if (!disposed) loadSnapshot(snap); },
      (err) => { if (!disposed) setError(toErrorMessage(err)); },
    ).finally(() => { if (!disposed) setAction(null); });
    return () => { disposed = true; mounted.current = false; };
  }, [loadSnapshot]);

  const update: DriveModeSettingsUpdateDto = {};
  if (draft && settings) {
    if (draft.playbackSpeed !== settings.playbackSpeed) update.playbackSpeed = draft.playbackSpeed;
    if (draft.ripSpeed !== settings.ripSpeed) update.ripSpeed = draft.ripSpeed;
    if (draft.ripPureRead !== settings.ripPureRead) update.ripPureRead = draft.ripPureRead;
  }
  const dirty = Object.keys(update).length > 0;
  const capability = modeApplied?.pureReadCapability ?? modeProbed?.capability;
  const unsupported = capability?.supported === false;
  const nv = settings?.plans?.rip.requiresConfirm === true;
  const canApply = !blocked && !busy && !dirty && !!settings?.plans;
  const canRip = canApply && (!nv || (confirmed && !unsupported));

  function edit(change: Partial<DriveModeSettingsDraft>) {
    if (draft) setDraft({ ...draft, ...change });
    setConfirmed(false);
  }

  // 只保存本页改动的字段。保存偏好不会应用到光驱。
  async function save(reset: boolean) {
    if (!current() || busy || !settings || (!reset && !dirty)) return;
    setAction(reset ? "reset" : "save");
    setError(null);
    setConfirmed(false);
    try {
      const next = await driveModeSettingsSet(reset ? { reset: true } : update);
      if (!current()) return;
      loadSnapshot(next);
      setModeApplied(null);
      toast.push({ source: "user", kind: "success", title: reset ? tr("已恢复默认策略") : tr("策略已保存"),
        message: tr("点击应用档位后，设置才会作用于当前光驱。") });
    } catch (err) {
      if (current()) setError(toErrorMessage(err));
    } finally {
      if (mounted.current) setAction(null);
    }
  }

  async function run(command: "probe" | DriveScenario) {
    if (!current() || blocked || busy ||
      (command === "playback" && !canApply) || (command === "rip" && !canRip)) return;
    setAction(command);
    setError(null);
    setConfirmed(false);
    const end = beginLocalProbe();
    try {
      // 租约和应用计划都可能在界面打开后变化。旧的确认不得授权新的持久档。
      const leases = await discLeaseSnapshot();
      if (!current()) return;
      if (leases.some((lease) => lease.drive === selected)) throw new Error(tr("光驱正在使用中。"));
      if (command === "probe") {
        const result = await driveModeProbe(selected);
        if (!current() || result.drive !== selected) return;
        setModeProbed(result);
        setModeApplied(null);
        return;
      }
      const latest = await driveModeSettingsGet();
      if (!current()) return;
      const plan = latest.plans[command];
      const before = settings?.plans[command];
      if (!before || plan.speedProfile !== before.speedProfile || plan.pureRead !== before.pureRead ||
        plan.requiresConfirm !== before.requiresConfirm || plan.nvWrite !== before.nvWrite) {
        loadSnapshot(latest);
        setError(tr("策略已更新，请核对后重新应用。"));
        return;
      }
      const result = await driveModeApply(selected, command, command === "rip" && nv && confirmed);
      if (!current() || result.drive !== selected) return;
      setModeProbed(null);
      setModeApplied(result);
      toast.push({
        source: "user", kind: result.ok ? "success" : "warn",
        title: badge + (result.ok ? command === "rip" ? tr(" 已应用抓取档") : tr(" 已应用播放档") : tr(" 驱动模式部分生效")),
        message: result.message,
      });
    } catch (err) {
      if (current()) setError(toErrorMessage(err));
    } finally {
      end();
      if (mounted.current) setAction(null);
    }
  }

  return (
    <div className="bs-tuning-block pioneer-settings" role="region" aria-label={badge + tr(" Pioneer 设置")}>
      <div className="bs-tuning-head">
        <h3 className="bs-tuning-title">{tr("Pioneer 设置 · {0}", badge)}</h3>
        <button type="button" className="btn small" disabled={busy || blocked}
          onClick={() => void run("probe")} title={tr("只读查询，可能需要管理员权限")}>
          {action === "probe" ? tr("读取中…") : tr("读取当前档位")}
        </button>
      </div>
      {action === "load" && <span className="muted">{tr("正在读取策略…")}</span>}
      {error && <FlatErrorStrip title={tr("驱动调校未完成")} message={error}
        hint={describeDriveModeError(error)} onDismiss={() => setError(null)} />}
      {settings?.warning && <FlatErrorStrip title={tr("已回退到默认策略")} message={settings.warning} />}
      {draft && settings?.plans && <>
        <div className="bs-rocker-stack">
          <ModeChoice label={tr("播放速度")} hint={tr("临时")} options={speedOptions()} value={draft.playbackSpeed}
            disabled={busy} onSelect={(playbackSpeed) => edit({ playbackSpeed })} />
          <ModeChoice label={tr("抓取速度")} hint={tr("临时")} options={speedOptions()} value={draft.ripSpeed}
            disabled={busy} onSelect={(ripSpeed) => edit({ ripSpeed })} />
          <ModeChoice<DriveRipPureRead> label={tr("抓取 PureRead")} hint={tr("Master 和 Perfect 持久写入")}
            options={[["off", tr("不改动")], ["master", "Master", unsupported], ["perfect", "Perfect", unsupported]]}
            value={draft.ripPureRead} disabled={busy} onSelect={(ripPureRead) => edit({ ripPureRead })} />
        </div>
        <div className="bs-policy-bar">
          <span className="bs-policy-text">{dirty ? tr("请先保存修改，再应用档位。") : tr("保存的策略适用于所有 Pioneer 光驱。")}</span>
          <div className="bs-policy-btns">
            <button type="button" className="btn small ghost" disabled={busy || (settings.isDefault && !dirty)}
              onClick={() => void save(true)}>{tr("恢复默认")}</button>
            <button type="button" className="btn small" disabled={busy || !dirty}
              onClick={() => void save(false)}>{action === "save" ? tr("保存中…") : tr("保存策略")}</button>
          </div>
        </div>
        {unsupported && <p className="bs-diag-note">{tr("此光驱不支持 PureRead。{0}请选择“不改动”。", capability.reason)}</p>}
        {nv && !dirty && !unsupported && (
          <label className="bs-hazard-interlock">
            <input type="checkbox" checked={confirmed} disabled={!canApply}
              onChange={(event) => setConfirmed(event.target.checked)} />
            <span>{tr("允许将 PureRead {0} 写入 {1}，断电后保留", PURE_READ_LABEL[settings.ripPureRead], badge)}</span>
          </label>
        )}
        <div className="bs-policy-bar">
          <span className="bs-policy-text">{blocked ? tr("等待光驱空闲") : tr("读取或应用档位可能需要管理员权限。")}</span>
          <div className="bs-policy-btns">
            <button type="button" className="btn small" disabled={!canApply} onClick={() => void run("playback")}
              title={describePlanShort(settings.plans.playback)}>
              {action === "playback" ? tr("应用中…") : tr("应用播放档")}
            </button>
            <button type="button" className="btn small" disabled={!canRip} onClick={() => void run("rip")}
              title={describePlanShort(settings.plans.rip)}>
              {action === "rip" ? tr("应用中…") : tr("应用抓取档")}
            </button>
          </div>
        </div>
      </>}

      {modeProbed !== null && (
        <div className="bs-readout-panel">
          <dl className="bs-spec-list">
            <SpecRow
              label={tr("PureRead 能力")}
              value={`${modeProbed.capability.supported ? tr("支持") : tr("不支持")} · ${modeProbed.capability.reason}`}
            />
            <SpecRow label={tr("F4 当前值")} value={describePureRead(modeProbed.settings)} mono />
            <SpecRow
              label={tr("静音/速度档")}
              value={`${modeProbed.settings.quietProfile.name} (${modeProbed.settings.quietProfile.value})`}
            />
          </dl>
          <div className="bs-policy-bar">
            <span className="bs-policy-text mono">
              F4 DUMP: {modeProbed.settings.rawHex.slice(0, 20)}…
            </span>
            <FlatCopyBtn text={modeProbed.settings.rawHex} label={tr("复制 F4 HEX")} />
          </div>
        </div>
      )}

      {modeApplied !== null && (
        <div className="bs-readout-panel">
          <div className="bs-policy-bar">
            <span className={`bs-chip ${modeApplied.ok ? "bs-chip-ok" : "bs-chip-warn"}`}>
              {modeApplied.ok ? tr("已读回校验") : tr("部分生效")}
            </span>
            <span className="bs-policy-text">{modeApplied.message}</span>
          </div>
          {modeApplied.pureReadError !== null && (
            <FlatErrorStrip
              title={tr("PureRead 未生效")}
              message={`[${modeApplied.pureReadError.code}] ${modeApplied.pureReadError.message}`}
              hint={describeDriveModeError(
                `[${modeApplied.pureReadError.code}] ${modeApplied.pureReadError.message}`,
              )}
            />
          )}
        </div>
      )}
    </div>
  );
}
