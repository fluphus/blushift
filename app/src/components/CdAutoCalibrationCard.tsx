/**
 * R114：CD 读偏移「自动校准（推荐）」主入口。
 *
 * 一键按用户确定的优先级解析读偏移：
 * 1) 用户显式固定覆盖；2) 官方 DriveOffsets 表精确匹配（命中不联网/不读盘）；
 * 3) 已落盘的已验证校准缓存（同驱动）；4) AR 云端自动校准（表未收录时）；
 * 5) EAC 911 参考盘离线校准（tentative 除非与表/缓存一致）；6) 手动/同厂商建议（需确认）；
 * 7) 回退 0（未验证警告）。
 *
 * 约束：
 * - 只通过 `lib/ipc.ts` 调后端；不直接访问光驱/网络（网络/读盘在后端命令里）；
 * - 只更新「状态卡 + 本地缓存」，不覆盖「光盘」页用户显式输入的手动偏移；
 * - 不伪造数据：offset/来源/证据徽标/时间全部来自后端 DTO。
 */

import { tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  CDCAL_EVENT,
  cdAutoCalibrate,
  cdCalibrationCancel,
  cdCalibrationClear,
  cdCalibrationResult,
  cdCalibrationStatus,
  toErrorMessage,
} from "../lib/ipc";
import {
  autoOffsetSourceLabel,
  cdAutoCalibrationHeadline,
  cdAutoCalibrationStatusBadge,
  cdErrorCode,
  cdCalibrationPhaseLabel,
  cdOffsetCandidateText,
  describeCdError,
  isCdCalibrationTerminalPhase,
} from "../lib/cd";
import { formatDiscIdHex } from "../lib/cd";
import type {
  CdAutoCalibrationDto,
  CdCalibrationEventDto,
  CdCalibrationJobStatusDto,
  CdCalibrationRecordDto,
  CdCalibrationStatusDto,
  CdProbeDto,
} from "../lib/types";

import { cdCalibrationJobOwner, cdCalibrationRecordLabel, rememberCdCalibrationJobOwner, cdOffsetNotice } from "../lib/cdCalibration";
import { DisclosureBody } from "./DisclosureBody";
import { MediaIcon } from "./MediaStart";
import { AutoUpdateSection } from "./AutoUpdateSection";
import OffsetCalibrationWizard from "./OffsetCalibrationWizard";

/** R114 优先级说明（与后端 `calibrate::AUTO_CALIBRATION_PRIORITY_NOTE` 同口径）。 */
const PRIORITY_STEPS: ReadonlyArray<{ title: string; detail: string }> = [
  {
    get title() { return tr("1. 手动固定偏移"); },
    get detail() { return tr("「音乐 CD」页的手动覆盖只对本次抓轨生效，优先级最高。"); },
  },
  {
    get title() { return tr("2. 官方 DriveOffsets 表精确匹配"); },
    get detail() { return tr("按光驱型号精确匹配，命中即可直接采用。"); },
  },
  {
    get title() { return tr("3. 本地已验证的校准记录"); },
    get detail() { return tr("同型号光驱已验证的校准结果，启动时自动加载。"); },
  },
  {
    get title() { return tr("4. AccurateRip 云端自动校准"); },
    get detail() { return tr("插入任意 AR 收录的商业 CD，整轨复核通过后标记为已验证。"); },
  },
  {
    get title() { return tr("5. EAC 911 参考盘离线校准"); },
    get detail() { return tr("按参考盘指纹离线匹配；未经交叉验证时标为暂定。"); },
  },
  {
    get title() { return tr("6. 手动确认 / 同厂商建议"); },
    get detail() { return tr("未验证，需你确认后才会使用。"); },
  },
  {
    get title() { return tr("7. 回退 0"); },
    get detail() { return tr("没有可信来源时回退 0，并标注未验证。"); },
  },
];

const CALIBRATION_PHASES: ReadonlySet<string> = new Set([
  "preparing",
  "ar_lookup",
  "reading",
  "analyzing",
  "verifying",
  "done",
  "error",
  "cancelled",
]);

function isCalibrationEvent(value: unknown): value is CdCalibrationEventDto {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.jobId === "string" &&
    typeof candidate.phase === "string" &&
    CALIBRATION_PHASES.has(candidate.phase) &&
    typeof candidate.percent === "number" &&
    Number.isFinite(candidate.percent) &&
    typeof candidate.message === "string"
  );
}

export interface CdAutoCalibrationCardProps {
  /** 当前光驱盘符（大写；空 = 未选择）。 */
  drive: string;
  /** 读取曲目后直接复用后端返回的本次生效偏移。 */
  probe: CdProbeDto | null;
  /** 抓轨/播放/探测/校准占用时禁用自动校准。 */
  disabled: boolean;
  /** 「光盘」页是否处于手动覆盖模式（用于展示“不覆盖用户输入”提示）。 */
  manualOffsetActive: boolean;
  /** 当前手动偏移输入文本（仅展示）。 */
  manualOffsetText: string | null;
  /** 校准写入/状态变化后回调（刷新工具/探测状态）。 */
  onChanged: () => void;
  onBusyChange: (busy: boolean) => void;
  hidden: boolean;
}

export default function CdAutoCalibrationCard({
  drive,
  probe,
  disabled,
  manualOffsetActive,
  manualOffsetText,
  onChanged,
  onBusyChange,
  hidden,
}: CdAutoCalibrationCardProps) {
  const id = useId();
  const [open, setOpen] = useState(false);
  const [advanced, setAdvanced] = useState(false);
  const [wizardBusy, setWizardBusy] = useState(false);
  const [checking, setChecking] = useState(false);
  const versions = useRef({ status: 0, result: 0 });
  const [status, setStatus] = useState<CdCalibrationStatusDto | null>(probe?.calibration ?? null);
  const [lastAuto, setLastAuto] = useState<CdAutoCalibrationDto | null>(null);
  const [jobId, setJobId] = useState<string | null>(null);
  const [progress, setProgress] = useState<CdCalibrationEventDto | null>(null);
  const [starting, setStarting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [showPriority, setShowPriority] = useState(false);

  const jobIdRef = useRef<string | null>(null);
  const startedHere = useRef<string | null>(null);
  jobIdRef.current = jobId;
  const disabledRef = useRef(disabled);
  disabledRef.current = disabled;
  const onChangedRef = useRef(onChanged);
  onChangedRef.current = onChanged;
  const startingRef = useRef(starting);
  startingRef.current = starting;
  /** 启动命令返回 jobId 之前先到的事件（极窄窗口）：确认 jobId 后再按该 id 应用。 */
  const pendingEventRef = useRef<CdCalibrationEventDto | null>(null);

  // cd_calibration_status 会打开设备读取身份。未读曲目时只在用户主动检查后调用。
  useLayoutEffect(() => {
    versions.current.status += 1;
    setChecking(false);
    setStatus(probe?.drive === drive ? probe.calibration : null);
  }, [drive, probe]);

  useEffect(() => () => {
    versions.current.status += 1;
    versions.current.result += 1;
  }, []);

  const refreshStatus = useCallback(async () => {
    if (
      drive.trim() === "" ||
      (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window))
    ) {
      setStatus(null);
      return;
    }
    const seq = ++versions.current.status;
    setChecking(true);
    setError(null);
    try {
      const next = await cdCalibrationStatus(drive);
      if (seq === versions.current.status) setStatus(next);
    } catch (raw) {
      if (seq === versions.current.status) setError(toErrorMessage(raw));
    } finally {
      if (seq === versions.current.status) setChecking(false);
    }
  }, [drive]);

  const refreshResult = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    const seq = ++versions.current.result;
    try {
      const snapshot: CdCalibrationJobStatusDto = await cdCalibrationResult();
      if (seq !== versions.current.result) return;
      // 最近一次结果属于全局槽。同盘符替换的设备也不能继承上一台的候选、证据或错误。
      const last = snapshot.lastAuto;
      if (last?.drive === drive && last.jobId === startedHere.current) {
        setLastAuto(last);
        if (last.status === "error" || last.status === "fallback" || last.status === "tentative") {
          setNotice(tr("未验证读偏移，请查看校准详情。"));
        } else if (last.status === "cancelled") {
          setNotice(tr("已取消校准。"));
        }
      }
      const active = snapshot.active;
      if (active === null || active.drive !== drive || cdCalibrationJobOwner(active.jobId) === "wizard") {
        if (jobIdRef.current !== null) {
          jobIdRef.current = null;
          setJobId(null);
          setStarting(false);
          setCancelling(false);
          void refreshStatus();
          onChangedRef.current();
        }
        return;
      }
      // 页面重新打开时可以接管仍在运行的同盘任务。
      if (!jobIdRef.current || jobIdRef.current === active.jobId) {
        startedHere.current = active.jobId;
        jobIdRef.current = active.jobId;
        setJobId(active.jobId);
        setProgress({
          jobId: active.jobId,
          phase: active.phase as CdCalibrationEventDto["phase"],
          percent: active.percent,
          message: active.message,
          track: null,
          at: active.startedAt,
        });
      }
    } catch (raw) {
      if (seq === versions.current.result) setError(toErrorMessage(raw));
    }
  }, [drive, refreshStatus]);

  // 切盘/换驱动时清空本入口的任务态，避免上一台光驱的进度/结果残留。
  useEffect(() => {
    jobIdRef.current = null;
    startedHere.current = null;
    setJobId(null);
    setProgress(null);
    setLastAuto(null);
    setStarting(false);
    setCancelling(false);
    pendingEventRef.current = null;
  }, [drive]);

  useEffect(() => {
    void refreshResult();
  }, [refreshResult]);

  /** 任务终态统一收尾（事件/兜底快照共用，避免状态残留）。 */
  const settleCalibration = useCallback(() => {
    jobIdRef.current = null;
    setJobId(null);
    setStarting(false);
    setCancelling(false);
    void refreshResult();
    void refreshStatus();
    onChangedRef.current();
  }, [refreshResult, refreshStatus]);

  /* ── 监听 cdcal://event（只处理本卡自己的 job；与向导同一通道互不干扰）── */
  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let disposed = false;
    let unlisten: UnlistenFn | null = null;
    listen<unknown>(CDCAL_EVENT, (incoming) => {
      if (disposed) return;
      const payload = incoming.payload;
      if (!isCalibrationEvent(payload)) return;
      const activeJob = jobIdRef.current;
      if (activeJob === null) {
        // 空闲时绝不接管未知任务（向导/其它光驱的事件不串台）；仅缓存启动返回
        // jobId 前的极窄窗口事件，start 成功后再按 jobId 校验应用。
        if (startingRef.current) pendingEventRef.current = payload;
        return;
      }
      if (payload.jobId !== activeJob) return;
      setProgress(payload);
      if (isCdCalibrationTerminalPhase(payload.phase)) settleCalibration();
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch((raw: unknown) => {
        if (!disposed) setError(toErrorMessage(raw));
      });
    return () => {
      disposed = true;
      if (unlisten !== null) unlisten();
    };
  }, [settleCalibration]);

  const startAuto = useCallback(
    async (force: boolean) => {
      if (drive.trim() === "" || disabledRef.current || startingRef.current || jobIdRef.current) return;
      startingRef.current = true;
      const seq = ++versions.current.result;
      setStarting(true);
      setError(null);
      setNotice(null);
      setProgress(null);
      try {
        const started = await cdAutoCalibrate(drive, null, force);
        rememberCdCalibrationJobOwner(started.jobId, "auto");
        if (seq !== versions.current.result) return;
        startedHere.current = started.jobId;
        setStarting(false);
        jobIdRef.current = started.jobId;
        setJobId(started.jobId);
        setLastAuto(null);
        const early = pendingEventRef.current;
        pendingEventRef.current = null;
        if (early !== null && early.jobId === started.jobId) {
          setProgress(early);
          if (isCdCalibrationTerminalPhase(early.phase)) {
            settleCalibration();
            return;
          }
        }
        // 兜底：事件丢失（尤其是极快的离线命中/失败）时用快照同步一次任务态。
        void refreshResult();
      } catch (raw) {
        if (seq !== versions.current.result) return;
        pendingEventRef.current = null;
        setStarting(false);
        setError(toErrorMessage(raw));
      }
    },
    [drive, refreshResult, settleCalibration],
  );

  const cancelAuto = useCallback(async () => {
    if (jobId === null) return;
    setCancelling(true);
    try {
      await cdCalibrationCancel(jobId);
    } catch (raw) {
      setError(toErrorMessage(raw));
      setCancelling(false);
      // 取消失败（例如任务其实已结束、终态事件丢失）：用快照兜底清空任务态。
      void refreshResult();
    }
  }, [jobId, refreshResult]);

  const clearSaved = useCallback(async () => {
    setClearing(true);
    setError(null);
    try {
      const removed = await cdCalibrationClear(drive, false);
      setNotice(
        removed > 0
          ? tr("已清除 {0} 条已保存校准（含备份），下次将重新按官方表解析", removed)
          : tr("没有可清除的已保存校准"),
      );
      startedHere.current = null;
      setLastAuto(null);
      await refreshStatus();
      onChangedRef.current();
    } catch (raw) {
      setError(toErrorMessage(raw));
    } finally {
      setClearing(false);
    }
  }, [drive, refreshStatus]);

  const copyError = useCallback(async () => {
    if (error === null) return;
    const hint = describeCdError(error);
    const text = hint === null ? error : `${error}\n\n${hint}`;
    try {
      await navigator.clipboard.writeText(text);
      setNotice(tr("失败原因已复制到剪贴板"));
    } catch {
      setNotice(tr("复制失败：请手动选择错误文本"));
    }
  }, [error]);

  const busy = starting || cancelling || checking || clearing || jobId !== null;
  useEffect(() => {
    onBusyChange(busy || wizardBusy);
    return () => onBusyChange(false);
  }, [busy, wizardBusy, onBusyChange]);

  const summary = cdOffsetNotice(status, manualOffsetActive ? manualOffsetText ?? "" : null);
  const effective = status?.effective ?? null;
  const savedRecord: CdCalibrationRecordDto | null = status?.record ?? null;
  const headline =
    lastAuto !== null
      ? cdAutoCalibrationHeadline(lastAuto)
      : savedRecord !== null
        ? tr("已保存校准：读偏移 {0}{1}（{2}）", savedRecord.offset >= 0 ? "+" : "", savedRecord.offset, savedRecord.verified ? tr("已验证") : tr("未验证"))
        : effective !== null && effective.adopted
          ? tr("{0}：读偏移 {1}{2}", autoOffsetSourceLabel(effective.source), effective.offset >= 0 ? "+" : "", effective.offset)
          : null;
  const savedHint =
    (savedRecord !== null && savedRecord.verified) ||
    effective?.source === "saved_calibration";
  const autoSummary = lastAuto?.summary || effective?.summary;
  const autoTime =
    lastAuto?.savedAt ??
    lastAuto?.completedAt ??
    savedRecord?.calibratedAt ??
    effective?.savedAt ??
    null;
  const percent = progress?.percent ?? 0;
  const errorHint = error !== null ? describeCdError(error) : null;
  // 官方表同厂商/容错候选只在本卡展示一处：优先用本次自动校准结果里的快照，
  // 否则回退到探测结果（向导不再重复列表，只保留选择/应用）。
  const tableCandidates =
    lastAuto !== null && lastAuto.tableCandidates.length > 0
      ? lastAuto.tableCandidates
      : (probe?.offsetCandidates ?? []);

  const showAuto = summary.state === "recommended";
  const unchecked = summary.state === "unchecked";
  const locked = disabled || busy || wizardBusy;
  return (
    <section className="cd-auto-calibration" aria-label={tr("读偏移自动校准")} hidden={hidden}>
      <div className="cd-offset-row" data-state={summary.state}>
        <div className="cd-offset-summary" role="status">
          <strong>{jobId || starting ? tr("正在校准") : checking ? tr("正在检查读偏移…") : summary.title}</strong>
          {!checking && !starting && !jobId && <span>{summary.help}</span>}
        </div>
        <div className="cd-offset-actions">
          {jobId !== null ? (
            <button type="button" className="btn small danger" onClick={() => void cancelAuto()} disabled={cancelling}>
              {cancelling ? tr("取消中…") : tr("取消校准")}
            </button>
          ) : showAuto && (
            <button type="button" className="btn small" onClick={() => void startAuto(false)} disabled={locked}
              title={tr("先检查官方表与已验证的校准，必要时联网查询并读取这张 CD")}>
              {starting ? tr("启动中…") : tr("自动校准")}
            </button>
          )}
          {unchecked ? (
            <button type="button" className="btn small ghost" disabled={locked} onClick={() => void refreshStatus()}
              title={tr("核对这台光驱的官方偏移和本地记录，不联网")}>{tr("检查校准")}</button>
          ) : (
            <button type="button" className="btn small ghost" aria-expanded={open} aria-controls={id}
              onClick={() => setOpen(!open)}>
              {open ? tr("收起") : tr("校准详情")} <MediaIcon kind="more" small />
            </button>
          )}
        </div>
      </div>
      {/* ── 进度 ── */}
      {jobId !== null && (
        <div aria-live="polite">
          <div
            className="cd-progress"
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(percent)}
            aria-label={tr("自动校准进度 {0}%", Math.round(percent))}
          >
            <div
              className="cd-progress-fill"
              style={{ width: `${Math.min(100, Math.max(0, percent))}%` }}
            />
          </div>
          <div className="cd-progress-text">
            <span>
              {cdCalibrationPhaseLabel(progress?.phase ?? "preparing")} · {Math.round(percent)}%
            </span>
            {progress ? <TaskDetails message={progress.message} /> : <span className="muted">{tr("等待进度…")}</span>}
          </div>
        </div>
      )}

      {error !== null && (
        <div className="error-note" role="alert">
          <div className="error-note-body">
            <div className="error-note-title">{tr("自动校准出错")}</div>
            <div className="error-note-message">{error}</div>
            {errorHint !== null && <div className="error-note-hint">{errorHint}</div>}
            {cdErrorCode(error) !== null && (
              <div className="error-note-hint muted">{tr("错误码 · {0}", cdErrorCode(error))}</div>
            )}
          </div>
          <div className="error-note-actions">
            <button type="button" className="btn ghost small" onClick={() => void copyError()}>
              {tr("复制错误")}
            </button>
            <button type="button" className="btn ghost small" onClick={() => setError(null)}>
              {tr("关闭")}
            </button>
          </div>
        </div>
      )}
      {notice !== null && (
        <p className="hint-line" role="status">
          {notice}
        </p>
      )}

      <DisclosureBody id={id} open={open} keepMounted>
        <div className="cd-offset-details">
          <p className="muted">
            {tr("自动校准先匹配官方偏移和本地记录。没有可用记录时，会尝试联网查询并读取这张 CD。")}
          </p>
          <div className="actions cd-auto-actions">
            {!showAuto && (
              <button type="button" className="btn small" onClick={() => void startAuto(false)} disabled={locked}>
                {tr("自动校准")}
              </button>
            )}
            <button
              type="button"
              className="btn small"
              onClick={() => void startAuto(true)}
              disabled={locked}
              title={tr("忽略已保存结果，重新读盘测量")}
            >
              {tr("重新校准")}
            </button>
            {(status?.records.length ?? 0) > 0 && (
              <button
                type="button"
                className="btn small ghost"
                onClick={() => void clearSaved()}
                disabled={locked}
                title={tr("清除已保存校准，恢复官方表匹配")}
              >
                {clearing ? tr("清除中…") : tr("清除已保存校准")}
              </button>
            )}
            <button
              type="button"
              className="btn small ghost"
              aria-expanded={showPriority}
              onClick={() => setShowPriority((current) => !current)}
            >
              {showPriority ? tr("收起优先级说明") : tr("查看优先级说明")}
            </button>
          </div>

          {showPriority && (
            <ol className="cd-auto-priority">
              {PRIORITY_STEPS.map((step, index) => (
                <li key={index}>
                  <strong>{step.title}</strong>：<span className="muted">{step.detail}</span>
                </li>
              ))}
            </ol>
          )}
          <div className="cd-auto-status" aria-live="polite">
            {(lastAuto || headline || autoTime) && <div className="cd-row">
              {lastAuto !== null && <span className="muted">{tr("上次自动校准")}</span>}
              {headline !== null && <strong>{headline}</strong>}
              {lastAuto !== null && <span className="muted">{cdAutoCalibrationStatusBadge(lastAuto.status).text}</span>}
              {autoTime !== null && <span className="muted">· {autoTime}</span>}
            </div>}
            {savedHint && (
              <p className="hint-line" role="status">
                {tr("校准记录保存在本机，抓轨时优先采用官方精确匹配。")}
              </p>
            )}
            {(autoSummary || savedHint || lastAuto !== null) && (
              <details className="cd-diagnostics">
                <summary>{tr("校准证据（诊断）")}</summary>
                {autoSummary && <p className="muted">{autoSummary}</p>}
                {savedHint && (
                  <p className="hint-line">
                    {tr("保存位置 · {0}", status?.storePath)}
                  </p>
                )}
                {lastAuto !== null && (
                  <ul className="cd-auto-evidence">
                    <li>{tr("来源 · {0}", autoOffsetSourceLabel(lastAuto.source))}</li>
                    {lastAuto.evidence.tableMatchedName !== null && (
                      <li>
                        {tr("官方表：")}{lastAuto.evidence.tableMatchedName}
                        {lastAuto.evidence.tableSubmissions !== null
                          ? tr("（{0} 次提交", lastAuto.evidence.tableSubmissions)
                          : "（"}
                        {lastAuto.evidence.tableRecords !== null
                          ? tr("，表内 {0} 条记录", lastAuto.evidence.tableRecords)
                          : ""}
                        {lastAuto.evidence.tableDate !== null
                          ? tr("，快照 {0}", lastAuto.evidence.tableDate)
                          : ""}
                        ）
                      </li>
                    )}
                    {lastAuto.evidence.arDiscId1 !== null && (
                      <li>
                        AR DiscID v1 {formatDiscIdHex(lastAuto.evidence.arDiscId1)}
                        {lastAuto.evidence.arConfidence !== null
                          ? ` · confidence ${lastAuto.evidence.arConfidence}`
                          : ""}
                        {lastAuto.evidence.arDbRecords !== null
                          ? tr(" · 数据库 {0} 条记录", lastAuto.evidence.arDbRecords)
                          : ""}
                      </li>
                    )}
                    {lastAuto.evidence.eacReferenceDiscId !== null && (
                      <li>
                        {tr("EAC 参考盘 CDDB")} {formatDiscIdHex(lastAuto.evidence.eacReferenceDiscId)}
                        {lastAuto.evidence.eacReferenceTitle !== null
                          ? ` · ${lastAuto.evidence.eacReferenceTitle}`
                          : ""}
                        {lastAuto.evidence.eacFingerprintMatch !== null
                          ? tr(" · 32 B 指纹命中 {0} 处", lastAuto.evidence.eacFingerprintMatch)
                          : ""}
                        {lastAuto.evidence.eacTentative === true ? tr(" · 未验证（暂定）") : ""}
                        {lastAuto.evidence.eacStabilityVerified === false
                          ? tr(" · 未做/未通过重复读校验")
                          : ""}
                      </li>
                    )}
                  </ul>
                )}
              </details>
            )}
            {lastAuto !== null && lastAuto.nextAction !== null && (
              <p className="hint-line" role="note">
                {lastAuto.nextAction}
              </p>
            )}
            {lastAuto !== null && lastAuto.suggestions.length > 0 && (
              <details className="cd-diagnostics" open>
                <summary>{tr("本次候选（{0}）", lastAuto.suggestions.length)}</summary>
                <ul className="notes">
                  {lastAuto.suggestions.map((suggestion, index) => (
                    <li key={`auto-suggestion-${suggestion.offset}-${index}`}>
                      {suggestion.offset >= 0 ? "+" : ""}
                      {suggestion.offset} ·{" "}
                      {suggestion.method === "eac_reference"
                        ? suggestion.confidence > 0
                          ? tr("EAC 参考盘（已交叉验证）")
                          : tr("EAC 参考盘（暂定）")
                        : suggestion.arFullTrackVerified
                          ? tr("AR 参考盘（整轨复核通过）")
                          : tr("AR 参考盘（未通过整轨复核）")}
                      {suggestion.fingerprintMatches !== null
                        ? tr(" · 32 B 指纹 {0} 处", suggestion.fingerprintMatches)
                        : ""}
                    </li>
                  ))}
                </ul>
              </details>
            )}
            {lastAuto !== null && lastAuto.warnings.length > 0 && (
              <details className="cd-diagnostics">
                <summary>{tr("自动校准警告（{0}）", lastAuto.warnings.length)}</summary>
                <ul className="notes">
                  {lastAuto.warnings.map((warning, index) => (
                    <li key={`auto-warning-${index}`}>{warning}</li>
                  ))}
                </ul>
              </details>
            )}
            {lastAuto !== null && lastAuto.error !== null && (
              <p className="hint-line" role="alert">
                {tr("自动校准失败 [{0}] · {1}", lastAuto.error.code, lastAuto.error.message)}
              </p>
            )}
            {status !== null && status.records.length > 0 && (
              <details className="cd-diagnostics">
                <summary>{tr("已保存的校准记录（{0}）", status.records.length)}</summary>
                <ul className="notes">
                  {status.records.map((record, index) => (
                    <li key={`saved-${record.driveKey}-${record.origin}-${index}`}>
                      {cdCalibrationRecordLabel(record)}
                      <span className="muted"> · {record.calibratedAt}</span>
                    </li>
                  ))}
                </ul>
              </details>
            )}
            {status?.warning !== null && status?.warning !== undefined && (
              <p className="hint-line">{status.warning}</p>
            )}
            {status?.recoveredFromBackup === true && (
              <p className="hint-line" role="status">
                {tr("设置文件损坏，已从 .bak 备份恢复。")}
              </p>
            )}
          </div>
          {/* ── 官方表同厂商/容错候选：全页只在此处展示（向导仅保留选择/应用）── */}
          {tableCandidates.length > 0 && (
            <details className="cd-diagnostics">
              <summary>
                {tr("官方表中同厂商的候选（{0}，未验证）", tableCandidates.length)}
              </summary>
              <ul className="notes">
                {tableCandidates.slice(0, 8).map((candidate, index) => (
                  <li key={`${candidate.name}-${candidate.offset}-${index}`}>
                    {cdOffsetCandidateText(candidate)} · {candidate.name}
                    {candidate.sameVendor ? tr("（同厂商）") : ""}
                  </li>
                ))}
              </ul>
              <p className="hint-line" role="note">
                {tr("写入持久校准请使用「高级偏移校准向导」。")}
              </p>
            </details>
          )}
          <button type="button" className="btn small ghost cd-advanced-trigger" aria-expanded={advanced}
            aria-controls={id + "-advanced"} onClick={() => setAdvanced(!advanced)}>
            {tr("高级校准与官方偏移表")} <MediaIcon kind="more" small />
          </button>
          <DisclosureBody id={id + "-advanced"} open={advanced} keepMounted>
            <OffsetCalibrationWizard drive={drive} probe={probe} disabled={busy || disabled}
              onApplied={onChanged} status={status} refreshStatus={refreshStatus} onBusyChange={setWizardBusy} />
            <section className="cd-offset-table" aria-label={tr("偏移表自动更新")}>
              <h3>{tr("官方偏移表（DriveOffsets.bin）")}</h3>
              <AutoUpdateSection component="driveOffsets" busy={locked}
                onOffsetsChanged={() => { void refreshStatus(); onChanged(); }} />
            </section>
          </DisclosureBody>
        </div>
      </DisclosureBody>
    </section>
  );
}
