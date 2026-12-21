import { labels, tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { hasHeadlessWork, mergeHeadlessForm, triggerBlocked, triggerNotice } from "../lib/driveAutomation";
import { formatDriveBadge, normalizeDriveId } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  dialogPickFolder,
  headlessCancel,
  headlessRunNow,
  toErrorMessage,
} from "../lib/ipc";
import type {
  HeadlessCdAudioMode,
  HeadlessMode,
  HeadlessMkvScope,
  HeadlessRunMode,
  HeadlessSettings,
  HeadlessStatusDto,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import {
  ExternalPlayActions,
  isExternalPlayablePath,
} from "./ExternalPlayActions";
import { useToast } from "./Toast";
import { HeadlessReviews } from "./HeadlessReviews";
import { automation, useDriveAutomation } from "./useDriveAutomation";

/** 与后端 `headless_daemon/config.rs` 的默认值/钳制范围保持一致（后端仍做最终校验）。 */
const DEFAULT_START_DELAY_SECONDS = 8;
const MAX_START_DELAY_SECONDS = 600;
const DEFAULT_MIN_LENGTH_SECONDS = 120;
const MAX_MIN_LENGTH_SECONDS = 86_400;
const DEFAULT_CACHE_MB = 128;
const MIN_CACHE_MB = 1;
const MAX_CACHE_MB = 4096;
const MAX_MIN_FREE_SPACE_GB = 10_000;
const MIN_CONCURRENT = 1;
const MAX_CONCURRENT = 4;

interface ModeOption {
  value: HeadlessMode;
  label: string;
}

const MODE_OPTIONS: readonly ModeOption[] = [
  { value: "backup", get label() { return tr("整盘备份"); } },
  { value: "mkv", get label() { return tr("保存视频（MKV）"); } },
];

interface MkvScopeOption {
  value: HeadlessMkvScope;
  label: string;
}

const MKV_SCOPE_OPTIONS: readonly MkvScopeOption[] = [
  { value: "all", get label() { return tr("全部标题"); } },
  { value: "main", get label() { return tr("仅主正片"); } },
  { value: "smart", get label() { return tr("智能选片"); } },
];

interface CdAudioModeOption {
  value: HeadlessCdAudioMode;
  label: string;
}

const CD_AUDIO_MODE_OPTIONS: readonly CdAudioModeOption[] = [
  { value: "perfect", get label() { return tr("Perfect（多遍校验）"); } },
  { value: "master", get label() { return tr("Master（单遍）"); } },
];

interface DiscKindOption {
  token: string;
  label: string;
}

/** 允许自动处理的视频盘类型（Audio CD 由 cdEnabled 单独控制）。 */
const DISC_KIND_OPTIONS: readonly DiscKindOption[] = [
  { token: "bd", get label() { return tr("蓝光"); } },
  { token: "uhd", get label() { return tr("4K 蓝光"); } },
  { token: "dvd", label: "DVD" },
];

/** 状态/结果里的任务种类显示（`backup` / `mkv` / `cd`）。 */
function runModeLabel(mode: HeadlessRunMode | null): string {
  switch (mode) {
    case "backup":
      return tr("整盘备份");
    case "mkv":
      return tr("保存视频（MKV）");
    case "cd":
      return tr("保存音乐 CD");
    default:
      return "—";
  }
}

interface FormState {
  enabled: boolean;
  outputDir: string;
  maxConcurrent: number;
  startDelayText: string;
  processExistingOnLaunch: boolean;
  videoEnabled: boolean;
  allowedDiscKinds: string[];
  mode: HeadlessMode;
  decrypt: boolean;
  mkvScope: HeadlessMkvScope;
  minLengthText: string;
  cacheText: string;
  ejectOnComplete: boolean;
  ejectOnFailure: boolean;
  cdEnabled: boolean;
  cdAudioMode: HeadlessCdAudioMode;
  cdWholeImage: boolean;
  cdSplitTracks: boolean;
  cdAutoMetadata: boolean;
  cdEjectOnComplete: boolean;
  minFreeSpaceText: string;
  webhookUrl: string;
  closeToTray: boolean;
  startOnLogin: boolean;
}

function formFromSettings(settings: HeadlessSettings): FormState {
  return {
    enabled: settings.enabled,
    outputDir: settings.outputDir,
    maxConcurrent: settings.maxConcurrent,
    startDelayText: String(settings.startDelaySeconds),
    processExistingOnLaunch: settings.processExistingOnLaunch,
    videoEnabled: settings.videoEnabled,
    allowedDiscKinds: [...settings.allowedDiscKinds],
    mode: settings.mode,
    decrypt: settings.decrypt,
    mkvScope: settings.mkvScope,
    minLengthText: String(settings.minLengthSeconds),
    cacheText: String(settings.cacheMb),
    ejectOnComplete: settings.ejectOnComplete,
    ejectOnFailure: settings.ejectOnFailure,
    cdEnabled: settings.cdEnabled,
    cdAudioMode: settings.cdAudioMode,
    cdWholeImage: settings.cdWholeImage,
    cdSplitTracks: settings.cdSplitTracks,
    cdAutoMetadata: settings.cdAutoMetadata,
    cdEjectOnComplete: settings.cdEjectOnComplete,
    minFreeSpaceText: String(settings.minFreeSpaceGb),
    webhookUrl: settings.webhookUrl,
    closeToTray: settings.closeToTray,
    startOnLogin: settings.startOnLogin,
  };
}

const EMPTY_FORM: FormState = {
  enabled: false,
  outputDir: "",
  maxConcurrent: 1,
  startDelayText: String(DEFAULT_START_DELAY_SECONDS),
  processExistingOnLaunch: false,
  videoEnabled: true,
  allowedDiscKinds: ["bd", "uhd", "dvd"],
  mode: "backup",
  decrypt: true,
  mkvScope: "all",
  minLengthText: String(DEFAULT_MIN_LENGTH_SECONDS),
  cacheText: String(DEFAULT_CACHE_MB),
  ejectOnComplete: true,
  ejectOnFailure: false,
  cdEnabled: false,
  cdAudioMode: "perfect",
  cdWholeImage: true,
  cdSplitTracks: false,
  cdAutoMetadata: true,
  cdEjectOnComplete: true,
  minFreeSpaceText: "0",
  webhookUrl: "",
  closeToTray: false,
  startOnLogin: false,
};

type ParsedNumber = { ok: true; value: number } | { ok: false; message: string };

function parseBoundedInt(
  text: string,
  label: string,
  min: number,
  max: number,
): ParsedNumber {
  const trimmed = text.trim();
  if (!/^\d+$/.test(trimmed)) {
    return { ok: false, message: tr("{0}需为 {1}–{2} 之间的整数。", label, min, max) };
  }
  const value = Number(trimmed);
  if (!Number.isInteger(value) || value < min || value > max) {
    return { ok: false, message: tr("{0}需为 {1}–{2} 之间的整数。", label, min, max) };
  }
  return { ok: true, value };
}

const PHASE_LABELS: Record<string, string> = labels({
  idle: "空闲",
  review: "待确认",
  waiting: "等待开始",
  queued: "排队中",
  starting: "启动中",
  running: "运行中",
  cancelling: "取消中",
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
  skipped: "已跳过",
  ejected: "已弹出",
  ejectFailed: "弹仓失败",
});

function phaseLabel(phase: string): string {
  return PHASE_LABELS[phase] ?? phase;
}

function phaseBadgeClass(phase: string): string {
  switch (phase) {
    case "running":
    case "completed":
      return "badge ok";
    case "starting":
    case "waiting":
    case "queued":
      return "badge neutral";
    case "cancelling":
    case "review":
    case "cancelled":
    case "skipped":
    case "ejected":
    case "ejectFailed":
      return "badge warn";
    case "failed":
      return "badge error";
    default:
      return "badge neutral";
  }
}

function outcomeLabel(outcome: string): string {
  switch (outcome) {
    case "success":
      return tr("成功");
    case "failed":
      return tr("失败");
    case "cancelled":
      return tr("已取消");
    case "skipped":
      return tr("已跳过");
    default:
      return outcome;
  }
}

function originLabel(origin: string): string {
  switch (origin) {
    case "insert":
      return tr("插盘触发");
    case "manual":
      return tr("手动触发");
    case "startup":
      return tr("启动扫描");
    default:
      return origin;
  }
}

/** 事件时间显示（后端为 UTC ISO-8601；这里只截取日期时间，避免额外依赖）。 */
function shortTime(at: string): string {
  const match = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2})/.exec(at);
  return match === null ? at : `${match[1]} ${match[2]}Z`;
}

type BusyKind = "pick" | "status" | null;

/**
 * Unified Headless V2：自动备份页。
 *
 * - 视频盘 BD/UHD/DVD 与 Audio CD 分别开关；
 * - 并发光驱数 1–4，超出上限自动 FIFO 排队；
 * - 每个任务独立延迟倒计时，运行时按光驱展示进度 / 排队 / 倒计时；
 * - 设置保存后按策略真实执行（V2 无 dry-run）；
 * - 弹仓、Webhook、空间保护集中在本卡片配置。
 */
export function HeadlessSettingsCard() {
  const toast = useToast();
  const { features, isWebUi, can } = useHostCapabilities();
  const state = useDriveAutomation("settings");
  const { status, canEdit } = state;
  const mountedRef = useRef(true);
  const [draft, setDraft] = useState<{ base: HeadlessSettings; values: FormState } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [dismissedError, setDismissedError] = useState<string | null>(null);
  const [localBusy, setBusy] = useState<BusyKind>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const savedSettings = status?.settings;
  const settingsLoaded = !!savedSettings;
  // 只有用户编辑后才保留草稿和原始值。进度、选片、其他光驱的即时保存都不能覆盖它。
  const form = draft?.values ?? (savedSettings ? formFromSettings(savedSettings) : EMPTY_FORM);
  const modified = draft !== null;
  const update = useCallback((patch: Partial<FormState>) => {
    if (!savedSettings) return;
    setDraft((current) => {
      const base = current?.base ?? savedSettings;
      const original = formFromSettings(base);
      const values = { ...(current?.values ?? original), ...patch };
      return JSON.stringify(values) === JSON.stringify(original) ? null : { base, values };
    });
  }, [savedSettings]);

  function toggleDiscKind(token: string) {
    update({
      allowedDiscKinds: form.allowedDiscKinds.includes(token)
        ? form.allowedDiscKinds.filter((value) => value !== token)
        : [...form.allowedDiscKinds, token],
    });
  }

  const busy = localBusy ?? state.action ?? (!status && state.reading ? "load" : null);
  const busyAny = busy !== null;
  const canCancel = can("headless_cancel");
  const activeRuns = status?.activeRuns ?? [];
  const queuedDrives = status?.queuedDrives ?? [];
  const pendingDrives = status?.pendingDrives ?? [];
  const hasAnyInFlight = hasHeadlessWork(status);
  const policies = Object.values(savedSettings?.drivePolicies ?? {});
  const lastDrive = status?.lastInsert?.drive;
  const awaitingReview = status?.reviews?.some((review) => normalizeDriveId(review.drive) === normalizeDriveId(lastDrive));
  const canRunNow = settingsLoaded && can("headless_run_now") && !!lastDrive && !!savedSettings.outputDir &&
    !modified && !awaitingReview && !state.readError &&
    !activeRuns.some(({ drive }) => drive === lastDrive) &&
    !queuedDrives.some(({ drive }) => drive === lastDrive);

  const persistForm = useCallback(async (): Promise<HeadlessStatusDto | null> => {
    if (!draft || !canEdit || automation.getSnapshot().action) return null;
    const concurrent = parseBoundedInt(
      String(form.maxConcurrent),
      tr("并发光驱数"),
      MIN_CONCURRENT,
      MAX_CONCURRENT,
    );
    if (!concurrent.ok) {
      setError(`[HEADLESS_INVALID] ${concurrent.message}`);
      return null;
    }
    const delay = parseBoundedInt(
      form.startDelayText,
      tr("插盘延迟（秒）"),
      0,
      MAX_START_DELAY_SECONDS,
    );
    if (!delay.ok) {
      setError(`[HEADLESS_INVALID] ${delay.message}`);
      return null;
    }
    const minLength = parseBoundedInt(
      form.minLengthText,
      tr("最短标题时长（秒）"),
      0,
      MAX_MIN_LENGTH_SECONDS,
    );
    if (!minLength.ok) {
      setError(`[HEADLESS_INVALID] ${minLength.message}`);
      return null;
    }
    const cache = parseBoundedInt(
      form.cacheText,
      tr("缓存（MB）"),
      MIN_CACHE_MB,
      MAX_CACHE_MB,
    );
    if (!cache.ok) {
      setError(`[HEADLESS_INVALID] ${cache.message}`);
      return null;
    }
    const minFree = parseBoundedInt(
      form.minFreeSpaceText,
      tr("最低剩余空间（GB）"),
      0,
      MAX_MIN_FREE_SPACE_GB,
    );
    if (!minFree.ok) {
      setError(`[HEADLESS_INVALID] ${minFree.message}`);
      return null;
    }
    if (form.enabled && form.outputDir.trim() === "") {
      setError(tr("请先选择自动备份的保存位置。"));
      return null;
    }
    if (form.enabled && !form.cdEnabled && !(form.videoEnabled && form.allowedDiscKinds.length)) {
      setError(tr("请至少选择一种要自动备份的光盘。"));
      return null;
    }
    if (form.cdEnabled && !form.cdWholeImage && !form.cdSplitTracks) {
      setError(tr("请为音乐 CD 至少选择一种保存方式。"));
      return null;
    }
    const webhookUrl = form.webhookUrl.trim();
    if (webhookUrl !== "" && !/^https?:\/\//i.test(webhookUrl)) {
      setError(tr("[HEADLESS_INVALID] Webhook 地址必须以 http:// 或 https:// 开头。"));
      return null;
    }

    const orderedKinds = DISC_KIND_OPTIONS.filter((option) =>
      form.allowedDiscKinds.includes(option.token),
    ).map((option) => option.token);
    const edited: HeadlessSettings = {
      enabled: form.enabled,
      outputDir: form.outputDir.trim(),
      maxConcurrent: concurrent.value,
      startDelaySeconds: delay.value,
      processExistingOnLaunch: form.processExistingOnLaunch,
      videoEnabled: form.videoEnabled,
      allowedDiscKinds: orderedKinds,
      mode: form.mode,
      decrypt: form.decrypt,
      mkvScope: form.mkvScope,
      minLengthSeconds: minLength.value,
      cacheMb: cache.value,
      ejectOnComplete: form.ejectOnComplete,
      ejectOnFailure: form.ejectOnFailure,
      cdEnabled: form.cdEnabled,
      cdAudioMode: form.cdAudioMode,
      cdWholeImage: form.cdWholeImage,
      cdSplitTracks: form.cdSplitTracks,
      cdAutoMetadata: form.cdAutoMetadata,
      cdEjectOnComplete: form.cdEjectOnComplete,
      minFreeSpaceGb: minFree.value,
      webhookUrl,
      closeToTray: form.closeToTray,
      startOnLogin: form.startOnLogin,
    };
    const saved = await automation.save("save", (now) => mergeHeadlessForm(now.settings, draft.base, edited));
    if (mountedRef.current) setDraft(null);
    return saved;
  }, [form, draft, canEdit]);

  const save = useCallback(async () => {
    setError(null);
    try {
      const saved = await persistForm();
      if (saved === null || !mountedRef.current) return;
      // lastError 属于最近一次任务，独立显示；不能把历史运行错误当作本次保存失败。
      const changes = [];
      if (savedSettings?.startOnLogin !== saved.settings.startOnLogin) {
        changes.push(saved.settings.startOnLogin ? tr("登录系统时将自动启动 Blushift。") : tr("已关闭登录自启。"));
      }
      if (triggerBlocked(saved)) {
        changes.push(tr("仅保存偏好，插盘后仍需手动操作。"));
      } else if (savedSettings?.enabled !== saved.settings.enabled) {
        changes.push(saved.settings.enabled ? tr("已开启插盘自动备份。") : tr("已关闭插盘自动备份。"));
      }
      toast.push({
        source: "user",
        kind: saved.warning ? "warn" : "success",
        title: tr("设置已保存"),
        message: changes.join("") || tr("已更新自动备份设置。"),
        detail: saved.warning ?? undefined,
      });
    } catch (saveError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(saveError));
    }
  }, [persistForm, savedSettings, toast]);

  const pickOutputDir = useCallback(async () => {
    setBusy("pick");
    setError(null);
    try {
      const picked = await dialogPickFolder({
        title: tr("选择自动备份的保存位置"),
        defaultPath: form.outputDir.trim() === "" ? null : form.outputDir.trim(),
      });
      if (picked !== null && mountedRef.current) {
        update({ outputDir: picked });
      }
    } catch (pickError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(pickError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [form.outputDir, update]);

  const runNow = useCallback(async () => {
    if (!canRunNow || !lastDrive || automation.getSnapshot().action) return;
    setError(null);
    try {
      const next = await automation.execute("run", () => headlessRunNow(lastDrive));
      if (!mountedRef.current) return;
      toast.push({
        source: "user",
        kind: "success",
        title: tr("已提交备份任务"),
        message: tr("状态：{0}。", phaseLabel(next.phase)),
        detail: next.lastError ?? undefined,
      });
    } catch (runError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(runError));
    }
  }, [canRunNow, lastDrive, toast]);

  const cancel = useCallback(async (drive: string | null = null) => {
    if (!canCancel || automation.getSnapshot().action) return;
    setError(null);
    try {
      await automation.execute("cancel", () => headlessCancel(drive));
      if (!mountedRef.current) return;
      toast.push({
        source: "user",
        kind: "info",
        title: drive ? tr("已取消 {0} 的自动备份任务", formatDriveBadge(drive)) : tr("已取消全部自动备份任务"),
        message: tr("等待/排队任务立即取消；运行中任务在收尾后停止。"),
      });
    } catch (cancelError) {
      if (mountedRef.current) setError(toErrorMessage(cancelError));
    }
  }, [canCancel, toast]);

  async function refresh(discardDraft = false) {
    if (!state.allowed || busyAny) return;
    setBusy("status");
    setError(null);
    try {
      await automation.refresh(!settingsLoaded || discardDraft);
      if (discardDraft && !automation.getSnapshot().readError && mountedRef.current) setDraft(null);
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }

  const lastResult = status?.lastResult ?? null;
  const lastInsert = status?.lastInsert ?? null;
  const events = status?.events ?? [];
  const toggleChanged = settingsLoaded && form.enabled !== savedSettings?.enabled;
  const blocked = triggerBlocked(status);
  const saveLabel = !toggleChanged || blocked ? tr("保存设置") : form.enabled ? tr("保存并启用") : tr("保存并关闭");

  return (
    <section className="panel headless-card" aria-label={tr("自动备份设置")}>
      <div className="auto-heading">
        <div>
          <h2>{tr("插盘后自动备份")}</h2>
          <p>{tr("适用于所有光驱。只处理下方勾选的影碟和音乐 CD。")}</p>
          <p>{tr("可在各光驱页单独选择插盘后的操作。")}</p>
        </div>
        <span className="auto-status" role="status">
          {!savedSettings ? busy === "load" ? tr("读取中…") : tr("未读取设置")
            : blocked ? tr("手动模式")
            : savedSettings.enabled ? tr("已启用") : tr("未启用")}
        </span>
        <button
          type="button"
          className="btn small ghost"
          onClick={() => void refresh()}
          disabled={busyAny || !state.allowed || state.reading}
          title={tr("刷新当前状态")}
        >
          {busy === "status" ? tr("刷新中…") : tr("刷新状态")}
        </button>
      </div>

      {blocked && <div className="hint-line" role="status">{triggerNotice(status)}</div>}
      {status !== null && status.warning !== null && (
        <div className="hint-line" role="status">
          {tr("设置警告 · {0}", status.warning)}
        </div>
      )}

      {status?.lastError && status.lastError !== dismissedError && (
        <ErrorNote
          title={tr("自动备份最近错误")}
          message={status.lastError}
          hint={tr("可在对应的光驱页查看任务详情。")}
          onDismiss={() => setDismissedError(status.lastError)}
        />
      )}

      {!!state.readError && (
        <ErrorNote title={tr("读取自动备份状态失败")} message={toErrorMessage(state.readError)} />
      )}
      {state.allowed && !canEdit && <div className="hint-line">{tr("此端只能查看自动备份设置。")}</div>}
      {error !== null && (
        <ErrorNote
          title={tr("自动备份操作失败")}
          message={error}
          hint={tr("请检查保存位置和备份选项。")}
          onDismiss={() => setError(null)}
        />
      )}
      <HeadlessReviews state={state} disabled={busyAny} />
      {status && hasAnyInFlight && (
        <div className="headless-status" aria-label={tr("自动备份状态")}>
          <div className="headless-status-row">
            <span className={phaseBadgeClass(status.phase)}>{phaseLabel(status.phase)}</span>
            <span className="headless-status-message">{status.message}</span>
            {!!status.reviews?.length && canCancel && <span className="muted">{tr("取消全部也会忽略待确认的选片。")}</span>}
            <button type="button" className="btn small ghost" disabled={busyAny || !canCancel}
              onClick={() => void cancel()} title={tr("取消所有等待中、排队中和运行中的任务")}>
              {busy === "cancel" ? tr("取消中…") : tr("取消全部")}
            </button>
          </div>
          {activeRuns.length > 0 && (
            <div className="headless-drive-list" aria-label={tr("活动任务")}>
              {activeRuns.map((run) => (
                <div
                  className="headless-drive-row"
                  key={`active-${run.drive}-${run.mode}`}
                >
                  <span className="headless-drive-name mono">{formatDriveBadge(run.drive)}</span>
                  <span className="headless-status-item">
                    <span className="muted">{runModeLabel(run.mode)}</span>
                    <span className={phaseBadgeClass(run.phase)}>
                      {phaseLabel(run.phase)}
                    </span>
                    <b className="headless-percent">
                      {Math.round(run.percent)}%
                    </b>
                  </span>
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => void cancel(run.drive)}
                    disabled={busyAny || !canCancel}
                  >
                    {tr("取消")}
                  </button>
                  {(run.destination !== null || run.message !== "") && (
                    <span className="headless-drive-detail">
                      {run.destination !== null && (
                        <span className="mono">{run.destination}</span>
                      )}
                      {run.destination !== null && run.message !== "" ? " · " : ""}
                      {run.message}
                    </span>
                  )}
                </div>
              ))}
            </div>
          )}

          {queuedDrives.length > 0 && (
            <div className="headless-drive-list" aria-label={tr("排队光驱")}>
              {queuedDrives.map((item) => (
                <div
                  className="headless-drive-row"
                  key={`queued-${item.drive}`}
                >
                  <span className="headless-drive-name mono">{formatDriveBadge(item.drive)}</span>
                  <span className="badge neutral">{tr("排队中")}</span>
                  <span>{runModeLabel(item.mode)}</span>
                  {item.label !== null && item.label !== "" && (
                    <span className="muted">{item.label}</span>
                  )}
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => void cancel(item.drive)}
                    disabled={busyAny || !canCancel}
                  >
                    {tr("移出")}
                  </button>
                </div>
              ))}
            </div>
          )}

          {pendingDrives.length > 0 && (
            <div className="headless-drive-list" aria-label={tr("等待中的光驱")}>
              {pendingDrives.map((item) => (
                <div
                  className="headless-drive-row"
                  key={`pending-${item.drive}`}
                >
                  <span className="headless-drive-name mono">{formatDriveBadge(item.drive)}</span>
                  <span className="badge neutral">
                    {tr("倒计时 {0} 秒", item.remainingSeconds)}
                  </span>
                  <span>{runModeLabel(item.mode)}</span>
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => void cancel(item.drive)}
                    disabled={busyAny || !canCancel}
                  >
                    {tr("取消")}
                  </button>
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      <fieldset className="auto-settings" disabled={busyAny || !settingsLoaded || !canEdit}>
        <div className="auto-row">
          <label className="headless-check" htmlFor="headless-enabled">
            <input
              id="headless-enabled"
              type="checkbox"
              role="switch"
              checked={form.enabled}
              onChange={(event) => update({ enabled: event.target.checked })}
            />
            <span>{tr("启用自动备份")}</span>
          </label>
          <span className="muted">
            {blocked ? tr("仅保存偏好，插盘后仍需手动操作。") : <>
              {form.startDelayText === "0" ? tr("插盘后立即开始") : tr("插盘 {0} 秒后开始", form.startDelayText)}
              {form.processExistingOnLaunch && tr("，也处理启动时已放入的光盘")}
            </>}
          </span>
        </div>
        <div className="auto-row">
          <label htmlFor="headless-output-dir">{tr("保存位置")}</label>
          <input id="headless-output-dir" className="cd-input headless-output"
            value={form.outputDir} spellCheck={false}
            placeholder={features.nativeDialog ? tr("选择保存备份的文件夹") : tr("输入服务器上的文件夹路径")}
            onChange={(event) => update({ outputDir: event.target.value })} />
          {features.nativeDialog && (
            <button type="button" className="btn" onClick={() => void pickOutputDir()}>
              {busy === "pick" ? tr("选择中…") : tr("选择文件夹")}
            </button>
          )}
        </div>
        <div className="auto-row">
          <label className="headless-toggle" htmlFor="headless-video-enabled">
            <input
              id="headless-video-enabled"
              type="checkbox"
              checked={form.videoEnabled}
              onChange={(event) =>
                update({ videoEnabled: event.target.checked })
              }
            />
            <span>{tr("影碟")}</span>
          </label>
          {form.videoEnabled ? (
            <>
              <select aria-label={tr("影碟备份方式")}
                id="headless-mode"
                className="cd-input headless-select"
                value={form.mode}
                onChange={(event) =>
                  update({ mode: event.target.value as HeadlessMode })
                }
              >
                {MODE_OPTIONS.map((option) => (
                  <option key={option.value} value={option.value}>
                    {option.label}
                  </option>
                ))}
              </select>
              {form.mode === "backup" ? (
                <label className="headless-check" htmlFor="headless-decrypt">
                  <input
                    id="headless-decrypt"
                    type="checkbox"
                    checked={form.decrypt}
                    onChange={(event) =>
                      update({ decrypt: event.target.checked })
                    }
                  />
                  <span>{tr("解密备份")}</span>
                </label>
              ) : (
                <select aria-label={tr("要保存的视频")}
                  id="headless-mkv-scope"
                  className="cd-input headless-select"
                  value={form.mkvScope}
                  onChange={(event) =>
                    update({
                      mkvScope: event.target.value as HeadlessMkvScope,
                    })
                  }
                >
                  {MKV_SCOPE_OPTIONS.map((option) => (
                    <option key={option.value} value={option.value}>
                      {option.label}
                    </option>
                  ))}
                </select>
              )}
              <label className="headless-check" htmlFor="headless-eject">
                <input
                  id="headless-eject"
                  type="checkbox"
                  checked={form.ejectOnComplete}
                  onChange={(event) =>
                    update({ ejectOnComplete: event.target.checked })
                  }
                />
                <span>{tr("完成后弹出光盘")}</span>
              </label>
              {form.mode === "mkv" && form.mkvScope === "smart" && (
                <span className="muted">{tr("自动选择正片或分集，无法确定时等你选片。")}</span>
              )}
            </>
          ) : <span className="muted">{tr("可备份整盘或保存视频")}</span>}
        </div>
        <div className="auto-row">
          <label className="headless-toggle" htmlFor="headless-cd-enabled">
            <input
              id="headless-cd-enabled"
              type="checkbox"
              checked={form.cdEnabled}
              onChange={(event) =>
                update({ cdEnabled: event.target.checked })
              }
            />
            <span>{tr("音乐 CD")}</span>
          </label>
          {form.cdEnabled ? (
            <>
              <label className="headless-check" htmlFor="headless-cd-whole">
                <input
                  id="headless-cd-whole"
                  type="checkbox"
                  checked={form.cdWholeImage}
                  onChange={(event) =>
                    update({ cdWholeImage: event.target.checked })
                  }
                />
                <span>{tr("整张专辑（FLAC + CUE）")}</span>
              </label>
              <label className="headless-check" htmlFor="headless-cd-split">
                <input
                  id="headless-cd-split"
                  type="checkbox"
                  checked={form.cdSplitTracks}
                  onChange={(event) =>
                    update({ cdSplitTracks: event.target.checked })
                  }
                />
                <span>{tr("单曲（FLAC）")}</span>
              </label>
              <label className="headless-check" htmlFor="headless-cd-eject">
                <input
                  id="headless-cd-eject"
                  type="checkbox"
                  checked={form.cdEjectOnComplete}
                  onChange={(event) =>
                    update({ cdEjectOnComplete: event.target.checked })
                  }
                />
                <span>{tr("完成后弹出光盘")}</span>
              </label>
            </>
          ) : <span className="muted">{tr("可保存整张专辑或每首歌曲")}</span>}
        </div>

        {!isWebUi && (
          <div className="auto-row">
            <label className="headless-check">
              <input
                id="headless-start-on-login"
                type="checkbox"
                role="switch"
                checked={form.startOnLogin}
                onChange={(event) => update({ startOnLogin: event.target.checked })}
              />
              <span>{tr("登录时启动 Blushift")}</span>
            </label>
            <label className="headless-check">
              <input
                id="headless-close-to-tray"
                type="checkbox"
                checked={form.closeToTray}
                onChange={(event) => update({ closeToTray: event.target.checked })}
              />
              <span>{tr("关闭窗口时最小化到托盘")}</span>
            </label>
          </div>
        )}
        <details className="headless-advanced">
          <summary>{tr("更多设置")}</summary>
          <div className="headless-grid">
            <label className="cd-field" htmlFor="headless-delay">
              <span className="cd-field-label">{tr("插盘后等待（秒）")}</span>
              <input
                id="headless-delay"
                type="number"
                min={0}
                max={MAX_START_DELAY_SECONDS}
                step={1}
                className="cd-input headless-number"
                value={form.startDelayText}
                onChange={(event) =>
                  update({ startDelayText: event.target.value })
                }
              />
            </label>
            <label className="cd-field" htmlFor="headless-max-concurrent">
              <span className="cd-field-label">{tr("同时运行的光驱数")}</span>
              <select
                id="headless-max-concurrent"
                className="cd-input headless-select"
                value={String(form.maxConcurrent)}
                onChange={(event) =>
                  update({ maxConcurrent: Number(event.target.value) })
                }
              >
                {[1, 2, 3, 4].map((count) => (
                  <option key={count} value={count}>
                    {tr("{0} 台", count)}
                  </option>
                ))}
              </select>
              <p className="headless-field-hint">{tr("超出上限的光驱自动排队")}</p>
            </label>
            <label className="cd-field" htmlFor="headless-min-free">
              <span className="cd-field-label">
                {tr("预留空间（GB，0 为自动）")}
              </span>
              <input
                id="headless-min-free"
                type="number"
                min={0}
                max={MAX_MIN_FREE_SPACE_GB}
                step={1}
                className="cd-input headless-number"
                value={form.minFreeSpaceText}
                onChange={(event) =>
                  update({ minFreeSpaceText: event.target.value })
                }
              />
              <p className="headless-field-hint">
                {tr("0 表示按盘型自动预留：UHD 100 / BD 55 / DVD 10 / CD 2 GB")}
              </p>
            </label>
          </div>
          <div className="headless-checks">
            <label className="headless-check" htmlFor="headless-process-existing">
              <input
                id="headless-process-existing"
                type="checkbox"
                checked={form.processExistingOnLaunch}
                onChange={(event) =>
                  update({ processExistingOnLaunch: event.target.checked })
                }
              />
              <span>{tr("启动时处理已插入的光盘")}</span>
            </label>
          </div>
          {form.videoEnabled && (
            <div className="headless-grid">
              <div className="cd-field mkv-field-wide">
                <span className="cd-field-label">{tr("自动备份的影碟类型")}</span>
                <div className="headless-checks">
                  {DISC_KIND_OPTIONS.map((option) => (
                    <label key={option.token} className="headless-check">
                      <input
                        type="checkbox"
                        checked={form.allowedDiscKinds.includes(option.token)}
                        onChange={() => toggleDiscKind(option.token)}
                      />
                      <span>{option.label}</span>
                    </label>
                  ))}
                </div>
              </div>
              <label className="cd-field" htmlFor="headless-cache">
                <span className="cd-field-label">{tr("缓存（MB）")}</span>
                <input
                  id="headless-cache"
                  type="number"
                  min={MIN_CACHE_MB}
                  max={MAX_CACHE_MB}
                  step={1}
                  className="cd-input headless-number"
                  value={form.cacheText}
                  onChange={(event) =>
                    update({ cacheText: event.target.value })
                  }
                />
              </label>
              {(form.mode === "mkv" || policies.includes("smart")) && (
                <label className="cd-field" htmlFor="headless-minlength">
                  <span className="cd-field-label">{tr("最短视频时长（秒）")}</span>
                  <input
                    id="headless-minlength"
                    type="number"
                    min={0}
                    max={MAX_MIN_LENGTH_SECONDS}
                    step={1}
                    className="cd-input headless-number"
                    value={form.minLengthText}
                    onChange={(event) =>
                      update({ minLengthText: event.target.value })
                    }
                  />
                </label>
              )}
              {form.mode !== "backup" && policies.includes("backup") && (
                <label className="headless-check" htmlFor="headless-decrypt">
                  <input id="headless-decrypt" type="checkbox" checked={form.decrypt}
                    onChange={(event) => update({ decrypt: event.target.checked })} />
                  <span>{tr("解密备份")}</span>
                </label>
              )}
              <label
                className="headless-check"
                htmlFor="headless-eject-on-failure"
              >
                <input
                  id="headless-eject-on-failure"
                  type="checkbox"
                  checked={form.ejectOnFailure}
                  onChange={(event) =>
                    update({ ejectOnFailure: event.target.checked })
                  }
                />
                <span>{tr("失败或取消时也弹出")}</span>
              </label>
            </div>
          )}
          {form.cdEnabled && (
            <div className="headless-grid">
              <label className="cd-field" htmlFor="headless-cd-audio-mode">
                <span className="cd-field-label">{tr("音乐 CD 校验方式")}</span>
                <select
                  id="headless-cd-audio-mode"
                  className="cd-input headless-select"
                  value={form.cdAudioMode}
                  onChange={(event) =>
                    update({
                      cdAudioMode: event.target.value as HeadlessCdAudioMode,
                    })
                  }
                >
                  {CD_AUDIO_MODE_OPTIONS.map((option) => (
                    <option key={option.value} value={option.value}>
                      {option.label}
                    </option>
                  ))}
                </select>
              </label>
              <label
                className="headless-check"
                htmlFor="headless-cd-metadata"
              >
                <input
                  id="headless-cd-metadata"
                  type="checkbox"
                  checked={form.cdAutoMetadata}
                  onChange={(event) =>
                    update({ cdAutoMetadata: event.target.checked })
                  }
                />
                <span>{tr("自动匹配专辑信息")}</span>
              </label>
            </div>
          )}
          <label className="cd-field" htmlFor="headless-webhook">
            <span className="cd-field-label">{tr("任务结束通知（Webhook 地址，留空关闭）")}</span>
            <input
              id="headless-webhook"
              type="text"
              className="cd-input mono"
              value={form.webhookUrl}
              spellCheck={false}
              placeholder="https://example.com/hook"
              onChange={(event) =>
                update({ webhookUrl: event.target.value })
              }
            />
            <p className="headless-field-hint">
              {tr("将向该地址发送任务结果")}
            </p>
          </label>
        </details>
        <div className="mkv-inline-row headless-actions">
          <button type="button" className="btn primary" onClick={() => void save()}
            disabled={!modified || state.resolving.size > 0}
            title={state.resolving.size > 0 ? tr("正在处理上一次操作，请稍候。") : undefined}>
            {busy === "save" ? tr("保存中…") : saveLabel}
          </button>
          {modified && (
            <button type="button" className="btn ghost" onClick={() => void refresh(true)}>
              {tr("重新载入设置")}
            </button>
          )}
          {modified && <span className="muted">{tr("更改将在保存后生效{0}", pendingDrives.length ? tr("，并取消等待中的任务") : "")}</span>}
          {modified && (!!status?.reviews?.length || queuedDrives.length > 0) && (
            <span className="muted">{tr("保存全局设置可能取消排队或待确认的任务，请先处理。")}</span>
          )}
        </div>
      </fieldset>

      {status && (
        <div className="auto-history">
          {lastInsert && (
            <div className="headless-status-row">
              <span className="muted">{tr("最近插入")}</span>
              <span>{formatDriveBadge(lastInsert.drive)} {lastInsert.discKindLabel} {lastInsert.label}</span>
              <span className="muted">{shortTime(lastInsert.at)}</span>
              <button type="button" className="btn small" onClick={() => void runNow()} disabled={busyAny || !canRunNow}
                title={awaitingReview ? tr("请先确认或忽略本次选片。") : modified ? tr("请先保存设置") : !savedSettings?.outputDir ? tr("请先设置保存位置") : tr("按已保存的设置备份这张光盘")}>
                {busy === "run" ? tr("提交中…") : tr("立即备份 {0}", formatDriveBadge(lastInsert.drive))}
              </button>
            </div>
          )}
          {lastResult !== null && (
            <div
              className="headless-result"
              aria-label={tr("最近一次自动备份结果")}
            >
              <div className="headless-status-row">
                <span className="muted">{tr("最近结果")}</span>
                <span
                  className={
                    lastResult.outcome === "success"
                      ? "badge ok"
                      : lastResult.outcome === "failed"
                        ? "badge error"
                        : "badge warn"
                  }
                >
                  {outcomeLabel(lastResult.outcome)}
                </span>
                <span className="muted mono">{formatDriveBadge(lastResult.drive)}</span>
                <span className="muted">{runModeLabel(lastResult.mode)}</span>
                <span className="muted">{originLabel(lastResult.origin)}</span>
                <span className="muted">
                  {shortTime(lastResult.finishedAt)}
                </span>
              </div>
              <div className="headless-result-message">
                {lastResult.message}
              </div>
              <div className="headless-status-row">
                {lastResult.destination !== null && (
                  <span className="headless-status-item">
                    {tr("输出：")}
                    <span className="muted mono">
                      {lastResult.destination}
                    </span>
                  </span>
                )}
                <span className="muted">
                  {tr("弹出光盘 · {0}",
                    lastResult.ejected
                    ? tr("已弹出")
                    : lastResult.ejectError === null
                      ? tr("未弹出")
                      : tr("失败"),
                  )}
                </span>
                {lastResult.ejectError !== null && (
                  <span className="headless-eject-error">
                    {lastResult.ejectError}
                  </span>
                )}
                {lastResult.jobId !== null && (
                  <span className="muted mono">{lastResult.jobId}</span>
                )}
              </div>
              {lastResult.destination !== null &&
                isExternalPlayablePath(lastResult.destination) && (
                  <ExternalPlayActions path={lastResult.destination} compact />
                )}
            </div>
          )}
          <details className="headless-advanced">
            <summary>{tr("运行记录与详情")}</summary>
            <div className="headless-status-row">
              <span className={phaseBadgeClass(status.phase)}>{phaseLabel(status.phase)}</span>
              <span className="headless-status-message">{status.message}</span>
            </div>
            {events.length > 0 && (
              <div className="headless-events" aria-label={tr("自动备份最近事件")}>
                <div className="headless-events-title">{tr("最近事件（最新在前）")}</div>
                <ul className="headless-event-list">
                  {events.slice(0, 8).map((event, index) => (
                    <li
                      key={`${event.at}-${index}`}
                      className={`headless-event headless-event-${event.level}`}
                    >
                      <span className="headless-event-time mono">
                        {shortTime(event.at)}
                      </span>
                      <span className="headless-event-phase">
                        {phaseLabel(event.phase)}
                      </span>
                      <span className="headless-event-message">{event.message}</span>
                    </li>
                  ))}
                </ul>
              </div>
            )}
            <div className="mkv-settings-path">{status.settingsPath}</div>
          </details>
        </div>
      )}
    </section>
  );
}
