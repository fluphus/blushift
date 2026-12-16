/**
 * R94：CD 读偏移校准向导（实验性；读偏移主入口仍为上方「自动校准（推荐）」卡）。
 *
 * 三块能力：
 * A. 手动 / 同厂商候选：同厂商候选明细只在推荐卡展示（避免同页重复候选）；本向导
 *    只提供「选择候选 / 应用」与手动输入，写入的是按光驱保存的持久校准（来源 = 手动
 *    确认，**未验证**）；与「光盘」页抓轨参数里只影响本次抓轨的「手动覆盖」语义不同。
 * B. AccurateRip 参考盘半自动校准（实验性）：用户插入一张在 AR 库中的普通商业 CD
 *    （非自刻盘）→ 偏移 0 只读 1–2 轨 → Frame450CRC 搜索 + 多轨交集 + 整轨复核 →
 *    唯一候选（或多候选/无命中/取消/超时原因）。**结果永不自动应用**，必须用户显式
 *    确认后写入；可取消、总时限 ≤60s。
 * C. 显示自动偏移的解析结果和已保存的校准记录，可清除当前光驱的校准记录。
 *
 * 约束：
 * - 仅通过 `lib/ipc.ts` 调后端；不访问光驱/不联网（网络在用户确认后的后端命令里）；
 * - 不伪造数据：所有 offset/confidence/命中明细都来自后端 DTO；
 * - 与推荐卡共用 `cdcal://event`：只处理本向导启动的 jobId（不接管其它入口/其它光驱
 *   的进度），结果只取当前光驱的 `last`，取消/换盘时清空本地状态；
 * - 无障碍：进度条 role=progressbar + aria-live；按钮 has aria-label/title。
 */

import { tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  CDCAL_EVENT,
  cdCalibrationApply,
  cdCalibrationCancel,
  cdCalibrationClear,
  cdCalibrationResult,
  cdCalibrationStart,
  toErrorMessage,
} from "../lib/ipc";
import { formatDriveBadge } from "../lib/format";
import {
  MANUAL_OFFSET_MAX,
  MANUAL_OFFSET_MIN,
  autoOffsetSourceLabel,
  cdCalibrationMethodLabel,
  cdCalibrationPhaseLabel,
  cdCalibrationResultBadge,
  cdErrorCode,
  describeCdError,
  isCdCalibrationTerminalPhase,
  isEacReferenceMethod,
  parseManualOffset,
} from "../lib/cd";
import type { CdCalibrationMethod } from "../lib/cd";
import type {
  CdCalibrationEventDto,
  CdCalibrationJobStatusDto,
  CdCalibrationOptionsDto,
  CdCalibrationResultDto,
  CdCalibrationStatusDto,
  CdCalibrationSuggestionDto,
  CdProbeDto,
} from "../lib/types";
import {
  cdCalibrationJobOwner,
  cdCalibrationRecordLabel,
  rememberCdCalibrationJobOwner,
} from "../lib/cdCalibration";

/** 校准风险提示（用户语言；保留实验性、需确认与末轨静音的已知边界）。 */
const RISK_HINT =
  "实验性功能：结果需你真机复核后确认写入；读偏移很大时，末轨末尾最多约 15 毫秒可能为静音。";

/** 校准方法的一句话说明（用户语言，不展开内部实现）。 */
function methodHint(method: CdCalibrationMethod): string {
  return method === "eac_reference"
    ? tr("需要一张 EAC 参考盘表中的实体 CD。")
    : tr("需要一张 AccurateRip 收录的普通商业 CD。");
}

/** 建议偏移的一句话（保留「已验证/未验证」状态，不暴露内部算法名）。 */
function suggestionText(suggestion: CdCalibrationSuggestionDto): string {
  const offset = `${suggestion.offset >= 0 ? "+" : ""}${suggestion.offset}`;
  if (isEacReferenceMethod(suggestion.method)) {
    const matches = suggestion.fingerprintMatches ?? 0;
    const verified = suggestion.confidence > 0;
    return tr("读偏移 {0}：EAC 参考盘命中 {1} 处（{2}/{3} 条表记录）{4}", offset, matches, suggestion.tracksConfirmed, suggestion.tracksTotal, verified ? tr("，已交叉验证") : "，tentative");
  }
  const verify = suggestion.arFullTrackVerified
    ? tr("整轨 AR 复核通过（confidence {0}）", suggestion.confidence)
    : tr("未通过整轨 AR 复核");
  return tr("读偏移 {0}：{1}（{2}/{3} 轨命中）", offset, verify, suggestion.tracksConfirmed, suggestion.tracksTotal);
}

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
    (candidate.track === null ||
      (typeof candidate.track === "number" && Number.isFinite(candidate.track))) &&
    typeof candidate.message === "string" &&
    typeof candidate.at === "string"
  );
}

interface CalibrationTarget {
  drive: string;
  probe: CdProbeDto | null;
}

/** 候选确认绑定到选择时的探测快照，扫描候选还绑定到来源任务。 */
interface PendingApply {
  target: CalibrationTarget;
  jobId: string | null;
  offset: number;
  origin:
    | "accurate_rip_calibration"
    | "eac_reference_disc_calibration"
    | "manual_confirmation";
}

export interface OffsetCalibrationWizardProps {
  /** 当前光驱盘符（大写字母；空 = 未选择）。 */
  drive: string;
  /** 当前探测结果（候选列表/身份/已保存状态来源；null = 尚未探测）。 */
  probe: CdProbeDto | null;
  /** 抓轨/探测等占用设备时禁用校准。 */
  disabled: boolean;
  /** 写入设置成功后回调（刷新探测结果里的读偏移建议/状态）。 */
  onApplied: () => void;
  status: CdCalibrationStatusDto | null;
  refreshStatus: () => Promise<void>;
  onBusyChange: (busy: boolean) => void;
}

export default function OffsetCalibrationWizard({
  drive,
  probe: incomingProbe,
  disabled,
  onApplied,
  status,
  refreshStatus,
  onBusyChange,
}: OffsetCalibrationWizardProps) {
  const probe = incomingProbe?.drive === drive ? incomingProbe : null;
  const target = useMemo(() => ({ drive, probe }), [drive, probe]);
  const targetRef = useRef<CalibrationTarget | null>(null);
  const resultTargetRef = useRef<{ jobId: string; target: CalibrationTarget } | null>(null);
  const resultVersion = useRef(0);
  const [result, setResult] = useState<CdCalibrationResultDto | null>(null);
  const [jobId, setJobId] = useState<string | null>(null);
  const [progress, setProgress] = useState<CdCalibrationEventDto | null>(null);
  const [starting, setStarting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [applying, setApplying] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [queuedApply, setPendingApply] = useState<PendingApply | null>(null);
  const [manualInput, setManualInput] = useState("");
  /** 官方表候选选择（值 = `probe.offsetCandidates` 下标；候选明细只在推荐卡展示）。 */
  const [selectedCandidate, setSelectedCandidate] = useState("");
  // B：校准方法（R113：AR 联网 / EAC 离线参考盘）+ 前置确认 + 选项
  const [method, setMethod] = useState<CdCalibrationMethod>("accurate_rip");
  const [commercialConfirmed, setCommercialConfirmed] = useState(false);
  const [eacDiscConfirmed, setEacDiscConfirmed] = useState(false);
  const [options, setOptions] = useState<CdCalibrationOptionsDto>({
    range: 2000,
    maxTracks: 2,
    timeoutMs: 60_000,
    verifyFullTrack: true,
  });
  const [referenceDisc, setReferenceDisc] = useState("");

  const jobIdRef = useRef<string | null>(null);
  jobIdRef.current = jobId;
  const disabledRef = useRef(disabled);
  disabledRef.current = disabled;
  const startingRef = useRef(starting);
  startingRef.current = starting;
  /** 启动命令返回 jobId 之前先到的事件（极窄窗口）：确认 jobId 后再按该 id 应用。 */
  const pendingEventRef = useRef<CdCalibrationEventDto | null>(null);

  useLayoutEffect(() => {
    targetRef.current = target;
    setResult(null);
    setPendingApply(null);
    setSelectedCandidate("");
    setNotice(null);
    setError(null);
    return () => {
      targetRef.current = null;
    };
  }, [target]);

  /* ── 状态加载 ── */
  const refreshResult = useCallback(async () => {
    const requestTarget = targetRef.current;
    if (requestTarget === null || requestTarget.drive !== drive || drive.trim() === "") return;
    const request = ++resultVersion.current;
    const isCurrent = () =>
      targetRef.current === requestTarget && request === resultVersion.current;
    try {
      const snapshot: CdCalibrationJobStatusDto = await cdCalibrationResult();
      if (!isCurrent()) return;
      const last = snapshot.last;
      const active = snapshot.active;
      if (
        last !== null &&
        last.drive === drive &&
        active === null &&
        (jobIdRef.current === null || last.jobId === jobIdRef.current)
      ) {
        // 同一份结果属于最初的探测上下文。切换光驱或重新探测时，刷新不会恢复旧候选。
        if (resultTargetRef.current?.jobId !== last.jobId) {
          resultTargetRef.current = { jobId: last.jobId, target: requestTarget };
        }
        setResult(resultTargetRef.current.target === requestTarget ? last : null);
      } else {
        setResult(null);
      }
      setPendingApply((pending) =>
        pending?.jobId != null && (active !== null || pending.jobId !== last?.jobId)
          ? null
          : pending,
      );
      const ownActive =
        active !== null &&
        active.drive === drive &&
        (cdCalibrationJobOwner(active.jobId) === "wizard" ||
          active.jobId === jobIdRef.current);
      if (ownActive) {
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
      } else if (jobIdRef.current !== null) {
        // 本任务已不在活动槽（结束/被取消且事件丢失）：清空本地任务态，避免卡死。
        jobIdRef.current = null;
        setJobId(null);
        setProgress(null);
        setStarting(false);
        setCancelling(false);
      }
    } catch (raw) {
      if (isCurrent()) setError(toErrorMessage(raw));
    }
  }, [drive]);

  // 切换盘符时清空活动任务的本地状态。
  useEffect(() => {
    jobIdRef.current = null;
    setJobId(null);
    setProgress(null);
    setStarting(false);
    setCancelling(false);
    pendingEventRef.current = null;
  }, [drive]);

  useEffect(() => {
    void refreshResult();
  }, [refreshResult, target]);

  /** 任务终态统一收尾（事件/兜底快照共用，避免状态残留）。 */
  const settleCalibration = useCallback(() => {
    jobIdRef.current = null;
    setJobId(null);
    setStarting(false);
    setCancelling(false);
    void refreshResult();
    void refreshStatus();
  }, [refreshResult, refreshStatus]);

  /* ── 监听 cdcal://event（只处理本向导自己的 job；与推荐卡同一通道互不干扰）── */
  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | null = null;
    listen<unknown>(CDCAL_EVENT, (incoming) => {
      if (disposed) return;
      const payload = incoming.payload;
      if (!isCalibrationEvent(payload)) return;
      const activeJob = jobIdRef.current;
      if (activeJob === null) {
        // 空闲时绝不接管未知任务（推荐卡/其它光驱的事件不串台）；仅缓存启动返回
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

  /* ── 操作 ── */
  const startCalibration = useCallback(async () => {
    if (drive.trim() === "" || disabledRef.current) return;
    const eac = isEacReferenceMethod(method);
    if (eac && !eacDiscConfirmed) {
      setError(
        tr("[CD_CAL_CONFIRM_REQUIRED] 请先确认插入的是 EAC 参考盘表中的实体 CD。"),
      );
      return;
    }
    if (!eac && !commercialConfirmed) {
      setError(
        tr("[CD_CAL_CONFIRM_REQUIRED] 请先确认插入的是 AccurateRip 库中的普通商业 CD。"),
      );
      return;
    }
    setStarting(true);
    setError(null);
    setNotice(null);
    setProgress(null);
    setResult(null);
    setPendingApply(null);
    try {
      const started = await cdCalibrationStart(
        drive,
        options,
        eac ? null : referenceDisc.trim() === "" ? null : referenceDisc.trim(),
        method,
      );
      rememberCdCalibrationJobOwner(started.jobId, "wizard");
      resultTargetRef.current = { jobId: started.jobId, target };
      if (targetRef.current?.drive !== drive) return;
      jobIdRef.current = started.jobId;
      setJobId(started.jobId);
      const early = pendingEventRef.current;
      pendingEventRef.current = null;
      if (early !== null && early.jobId === started.jobId) {
        setProgress(early);
        if (isCdCalibrationTerminalPhase(early.phase)) settleCalibration();
      }
      // 兜底：事件丢失（尤其是极快的取消/失败）时用快照同步一次任务态。
      void refreshResult();
    } catch (raw) {
      if (targetRef.current?.drive !== drive) return;
      pendingEventRef.current = null;
      setStarting(false);
      if (targetRef.current === target) setError(toErrorMessage(raw));
    }
  }, [
    commercialConfirmed,
    drive,
    eacDiscConfirmed,
    method,
    options,
    referenceDisc,
    refreshResult,
    settleCalibration,
    target,
  ]);

  const cancelCalibration = useCallback(async () => {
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

  const busy = starting || cancelling || applying || clearing || jobId !== null;
  useEffect(() => {
    onBusyChange(busy);
    return () => onBusyChange(false);
  }, [busy, onBusyChange]);
  const pendingApply =
    queuedApply?.target === target &&
    (queuedApply.jobId === null || queuedApply.jobId === result?.jobId)
      ? queuedApply
      : null;

  const queueApply = (offset: number, origin: PendingApply["origin"], jobId: string | null = null) => {
    setPendingApply({ target, offset, origin, jobId });
  };

  const applyPending = useCallback(async () => {
    if (pendingApply === null || busy || disabledRef.current || targetRef.current !== target) return;
    setApplying(true);
    setError(null);
    setNotice(null);
    try {
      if (pendingApply.jobId !== null) {
        const latest = await cdCalibrationResult();
        if (targetRef.current !== target) return;
        if (latest.active !== null || latest.last?.jobId !== pendingApply.jobId) {
          setPendingApply(null);
          setError(tr("[CD_CAL_NO_RESULT] 校准结果已更新，请重新选择候选。"));
          void refreshResult();
          return;
        }
      }
      if (disabledRef.current) return;
      const identity = pendingApply.target.probe?.identity ?? null;
      const record = await cdCalibrationApply(
        pendingApply.target.drive,
        pendingApply.offset,
        pendingApply.origin,
        true,
        identity === null
          ? null
          : {
              vendor: identity.vendor,
              product: identity.product,
              revision: identity.revision,
            },
      );
      if (targetRef.current === target) {
        setNotice(tr("已保存校准记录 · {0}", cdCalibrationRecordLabel(record)));
        setPendingApply(null);
        await refreshStatus();
      }
      onApplied();
    } catch (raw) {
      if (targetRef.current === target) {
        const message = toErrorMessage(raw);
        const code = cdErrorCode(message);
        if (code === "CD_CAL_RESULT_DRIVE_MISMATCH" || code === "CD_CAL_NO_RESULT") {
          setPendingApply(null);
          setSelectedCandidate("");
        }
        setError(message);
      }
    } finally {
      setApplying(false);
    }
  }, [busy, onApplied, pendingApply, refreshResult, refreshStatus, target]);

  const clearSaved = useCallback(async () => {
    setClearing(true);
    setError(null);
    try {
      const removed = await cdCalibrationClear(drive, false);
      if (targetRef.current === target) {
        setNotice(removed > 0 ? tr("已清除 {0} 条校准记录", removed) : tr("没有可清除的校准记录"));
        setPendingApply(null);
        await refreshStatus();
      }
      onApplied();
    } catch (raw) {
      if (targetRef.current === target) setError(toErrorMessage(raw));
    } finally {
      setClearing(false);
    }
  }, [drive, onApplied, refreshStatus, target]);

  const manualOffset = parseManualOffset(manualInput);
  const effective = status?.effective ?? null;
  const savedRecords = status?.records ?? [];
  const effectiveTone =
    effective === null ? "neutral" : effective.adopted && effective.verified ? "ok" : "warn";
  const arResult = result?.method === "accurate_rip" ? result : null;
  const arUnverified =
    arResult?.status === "unique" && !arResult.candidates[0]?.arFullTrackVerified;
  const lastBadge = arUnverified
    ? { tone: "warn", text: tr("唯一候选（未通过整轨复核）") }
    : result !== null
      ? cdCalibrationResultBadge(result.status)
      : null;
  const errorHint = error !== null ? describeCdError(error) : null;
  const percent = progress?.percent ?? 0;
  /** 当前从官方表候选中选中的一项（仅用于选择/应用；明细只在推荐卡展示）。 */
  const selectedCandidateDto =
    selectedCandidate !== "" && probe !== null
      ? (probe.offsetCandidates[Number(selectedCandidate)] ?? null)
      : null;

  // R113：失败原因可复制（含错误码提示；clipboard 不可用时提示手动选择）。
  const copyError = useCallback(async () => {
    if (error === null) return;
    const text = errorHint === null ? error : `${error}\n\n${errorHint}`;
    try {
      await navigator.clipboard.writeText(text);
      setNotice(tr("校准失败原因已复制到剪贴板"));
    } catch {
      setNotice(tr("复制失败：请手动选择上方错误文本"));
    }
  }, [error, errorHint]);

  if (drive.trim() === "") {
    return null;
  }

  return (
    <section className="cd-calibration" aria-label={tr("读偏移校准向导（实验性 · 高级）")}>
      <div className="card-head">
        <h2 className="card-title">{tr("读偏移校准向导（实验性 · 高级）")}</h2>
        <span className={`badge ${effectiveTone}`}>{effective ? autoOffsetSourceLabel(effective.source) : tr("未检查")}</span>
        <span className="card-meta">{formatDriveBadge(drive)}</span>
      </div>

      <p className="hint-line" role="note">
        {tr(RISK_HINT)}
      </p>
      {status !== null && (
        <div className="cd-calibration-status">
          <span className="cd-field-label">{tr("自动偏移设置")}</span>
          <span>{!effective ? tr("暂未获取自动偏移状态")
            : effective.adopted ? tr("读偏移 {0}{1}", effective.offset > 0 ? "+" : "", effective.offset)
            : effective.needsConfirmation ? tr("候选偏移待确认，尚未采用") : tr("未匹配到已验证的偏移")}</span>
          <TaskDetails message={[effective?.summary, effective?.fallbackReason].filter(Boolean).join("\n")} />
          {status.warning !== null && (
            <span className="badge warn" title={status.warning}>
              {status.recoveredFromBackup ? tr("已从备份读取") : tr("设置读取失败")}
            </span>
          )}
        </div>
      )}
      {savedRecords.length > 0 && (
        <div className="cd-calibration-status">
          <span className="cd-field-label">{tr("已保存记录")}</span>
          <ul className="cd-calibration-list">
            {savedRecords.map((record) => (
              <li key={`${record.driveKey}-${record.origin}-${record.calibratedAt}`}>
                {cdCalibrationRecordLabel(record)}
                <TaskDetails message={record.summary} />
              </li>
            ))}
          </ul>
          <button
            type="button"
            className="btn ghost small"
            onClick={() => void clearSaved()}
            disabled={busy || disabled}
          >
            {clearing ? tr("清除中…") : tr("清除已保存校准")}
          </button>
        </div>
      )}
      {status !== null && (
        <details style={{ marginTop: 6 }}>
          <summary className="muted">{tr("校准设置文件位置（诊断）")}</summary>
          <span className="mono cd-tool-path" title={status.storePath}>
            {status.storePath}
          </span>
        </details>
      )}
      {status?.warning !== null && status?.warning !== undefined && (
        <p className="hint-line">{status.warning}</p>
      )}

      {/* ── A. 手动 / 同厂商候选（写入持久校准设置）── */}
      <h3 className="cd-subhead">{tr("A. 手动输入 / 同厂商候选（写入持久校准）")}</h3>
      {probe === null ? (
        <p className="muted">{tr("读取曲目后可选官方表候选，或直接手动输入。")}</p>
      ) : probe.offsetCandidates.length === 0 ? (
        <p className="muted">
          {tr("官方表未收录该光驱：可手动输入，或使用下方参考盘扫描。")}
        </p>
      ) : (
        <div className="cd-row cd-calibration-manual">
          <label className="cd-field">
            <span className="cd-field-label">{tr("选择官方表候选（未验证）")}</span>
            <select
              className="cd-select"
              value={selectedCandidate}
              onChange={(event) => setSelectedCandidate(event.target.value)}
              disabled={busy || disabled}
            >
              <option value="">{tr("不使用候选")}</option>
              {probe.offsetCandidates.map((candidate, index) => (
                <option key={`${candidate.name}-${candidate.offset}-${index}`} value={index}>
                  {candidate.offset >= 0 ? "+" : ""}
                  {candidate.offset}
                  {candidate.sameVendor ? tr("（同厂商）") : ""} · {candidate.name}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            className="btn"
            onClick={() => {
              if (selectedCandidateDto === null) return;
              queueApply(selectedCandidateDto.offset, "manual_confirmation");
            }}
            disabled={selectedCandidateDto === null || busy || disabled}
            title={tr("把所选候选写入持久校准（未验证）")}
          >
            {tr("应用所选候选")}
          </button>
        </div>
      )}
      <div className="cd-row cd-calibration-manual">
        <label className="cd-field">
          <span className="cd-field-label">
            {tr("手动读偏移（{0} 至 {1} 个采样）", MANUAL_OFFSET_MIN, MANUAL_OFFSET_MAX)}
          </span>
          <input
            className="cd-input"
            type="text"
            inputMode="numeric"
            value={manualInput}
            onChange={(event) => setManualInput(event.target.value)}
            placeholder={tr("如 +667 / -54 / 0")}
            disabled={busy || disabled}
            spellCheck={false}
            aria-invalid={manualInput.trim() !== "" && manualOffset === null}
          />
        </label>
        <button
          type="button"
          className="btn"
          onClick={() => {
            if (manualOffset === null) return;
            queueApply(manualOffset, "manual_confirmation");
          }}
          disabled={manualOffset === null || busy || disabled}
          title={tr("把手动输入的偏移写入持久校准（未验证）")}
        >
          {tr("使用手动偏移")}
        </button>
      </div>

      {/* ── B. 自动校准（R113：AR 联网 / EAC 离线参考盘）── */}
      <h3 className="cd-subhead">{tr("B. 参考盘扫描（实验性）")}</h3>
      <div className="cd-calibration-methods" role="radiogroup" aria-label={tr("校准方法")}>
        {(["accurate_rip", "eac_reference"] as CdCalibrationMethod[]).map((value) => (
          <label
            key={value}
            className={`cd-calibration-method ${method === value ? "active" : ""}`}
          >
            <input
              type="radio"
              name="cd-calibration-method"
              value={value}
              checked={method === value}
              onChange={() => setMethod(value)}
              disabled={busy || disabled}
            />
            <span className="cd-calibration-method-text">
              <strong>{cdCalibrationMethodLabel(value)}</strong>
              <span className="muted">{methodHint(value)}</span>
            </span>
          </label>
        ))}
      </div>

      {isEacReferenceMethod(method) ? (
        <>
          <ul className="cd-calibration-steps">
            <li>{tr("插入一张")} <strong>{tr("EAC 参考盘表内")}</strong>{tr("的实体 CD（不能是自刻盘）。")}</li>
            <li>{tr("离线读取参考段并与表内指纹比对，唯一命中才给出建议偏移。")}</li>
            <li>{tr("重复读一致且与已知偏移一致时标记为已验证，否则标为暂定。")}</li>
          </ul>
          <label className="check-row">
            <input
              type="checkbox"
              checked={eacDiscConfirmed}
              onChange={(event) => setEacDiscConfirmed(event.target.checked)}
              disabled={busy || disabled}
            />
            {tr("我确认插入的是 EAC 参考盘表中的实体 CD（非自刻盘）")}
          </label>
        </>
      ) : (
        <>
          <ul className="cd-calibration-steps">
            <li>{tr("插入一张 AccurateRip 收录的普通商业 CD（不能是自刻盘）。")}</li>
            <li>{tr("以偏移 0 读取 1–2 条轨，并在搜索半径内做多轨比对。")}</li>
            <li>{tr("唯一命中后用该偏移重读，做整轨 AccurateRip 复核。")}</li>
            <li>{tr("结果需确认后才会写入；可随时取消。")}</li>
          </ul>
          <label className="check-row">
            <input
              type="checkbox"
              checked={commercialConfirmed}
              onChange={(event) => setCommercialConfirmed(event.target.checked)}
              disabled={busy || disabled}
            />
            {tr("我确认插入的是 AccurateRip 库中的普通商业 CD（非自刻盘）")}
          </label>
        </>
      )}

      <div className="cd-settings-grid">
        {!isEacReferenceMethod(method) && (
          <label className="cd-field">
            <span className="cd-field-label">{tr("搜索半径（1–2939）")}</span>
            <input
              className="cd-input"
              type="number"
              min={1}
              max={2939}
              value={options.range ?? 2000}
              onChange={(event) =>
                setOptions((current) => ({ ...current, range: Number(event.target.value) }))
              }
              disabled={busy || disabled}
            />
          </label>
        )}
        {!isEacReferenceMethod(method) && (
          <label className="cd-field">
            <span className="cd-field-label">{tr("读取轨数（1–2）")}</span>
            <input
              className="cd-input"
              type="number"
              min={1}
              max={2}
              value={options.maxTracks ?? 2}
              onChange={(event) =>
                setOptions((current) => ({ ...current, maxTracks: Number(event.target.value) }))
              }
              disabled={busy || disabled}
            />
          </label>
        )}
        <label className="cd-field">
          <span className="cd-field-label">{tr("总时限（秒，5–60）")}</span>
          <input
            className="cd-input"
            type="number"
            min={5}
            max={60}
            value={Math.round((options.timeoutMs ?? 60_000) / 1000)}
            onChange={(event) =>
              setOptions((current) => ({
                ...current,
                timeoutMs: Number(event.target.value) * 1000,
              }))
            }
            disabled={busy || disabled}
          />
        </label>
        {!isEacReferenceMethod(method) && (
          <label className="cd-field">
            <span className="cd-field-label">{tr("参考盘名称（可选，写入结论）")}</span>
            <input
              className="cd-input"
              type="text"
              value={referenceDisc}
              onChange={(event) => setReferenceDisc(event.target.value)}
              placeholder={tr("如专辑名/盘面描述")}
              disabled={busy || disabled}
              maxLength={200}
              spellCheck={false}
            />
          </label>
        )}
      </div>
      <label className="check-row">
        <input
          type="checkbox"
          checked={options.verifyFullTrack ?? true}
          onChange={(event) =>
            setOptions((current) => ({ ...current, verifyFullTrack: event.target.checked }))
          }
          disabled={busy || disabled}
        />
        {isEacReferenceMethod(method)
          ? tr("重复读一次参考段做稳定校验（推荐）")
          : tr("按唯一候选重读并做整轨 AR 复核（保存 AR 校准需要通过）")}
      </label>

      <div className="actions">
        <button
          type="button"
          className="btn primary"
          onClick={() => void startCalibration()}
          disabled={
            busy ||
            disabled ||
            (isEacReferenceMethod(method) ? !eacDiscConfirmed : !commercialConfirmed)
          }
          title={
            disabled
              ? tr("抓轨/播放/探测占用中，暂不能校准")
              : isEacReferenceMethod(method)
                ? tr("开始 EAC 离线校准（实验性）")
                : tr("开始 AR 校准（实验性）")
          }
        >
          {starting
            ? tr("启动中…")
            : jobId !== null
              ? tr("校准进行中…")
              : isEacReferenceMethod(method)
                ? tr("开始 EAC 离线校准")
                : tr("开始 AR 校准")}
        </button>
        <button
          type="button"
          className="btn danger"
          onClick={() => void cancelCalibration()}
          disabled={jobId === null || cancelling}
          title={tr("取消校准（会终止当前读盘）")}
        >
          {cancelling ? tr("取消中…") : tr("取消校准")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => {
            void refreshResult();
            void refreshStatus();
          }}
          title={tr("重新读取校准状态")}
        >
          {tr("刷新校准状态")}
        </button>
      </div>

      {jobId !== null && (
        <div aria-live="polite">
          <div
            className="cd-progress"
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(percent)}
            aria-label={tr("校准进度 {0}%", Math.round(percent))}
          >
            <div
              className="cd-progress-fill"
              style={{ width: `${Math.min(100, Math.max(0, percent))}%` }}
            />
          </div>
          <div className="cd-progress-text">
            <span>
              {cdCalibrationPhaseLabel(progress?.phase ?? "preparing")} · {Math.round(percent)}%
              {progress?.track !== null && progress?.track !== undefined
                ? tr(" · 轨道 {0}", progress.track)
                : ""}
            </span>
            {progress ? <TaskDetails message={progress.message} /> : <span className="muted">{tr("等待进度…")}</span>}
          </div>
        </div>
      )}

      {error !== null && (
        <div className="error-note" role="alert">
          <div className="error-note-body">
            <div className="error-note-title">{tr("读偏移校准出错")}</div>
            <div className="error-note-message">{error}</div>
            {errorHint !== null && <div className="error-note-hint">{errorHint}</div>}
          </div>
          <div className="error-note-actions">
            <button
              type="button"
              className="btn ghost small"
              onClick={() => void copyError()}
              title={tr("复制失败原因（含错误码提示）")}
            >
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

      {/* ── 结果 ── */}
      {result !== null && (
        <div className="cd-calibration-result" aria-live="polite">
          <div className="cd-row">
            <span className="cd-field-label">{tr("最近一次校准")}</span>
            {lastBadge !== null && <span className={`badge ${lastBadge.tone}`}>{lastBadge.text}</span>}
            <span className="badge neutral">{cdCalibrationMethodLabel(result.method)}</span>
            <span className="muted">
              {tr("{0} · 耗时 {1} 秒 · {2}{3}",
                result.completedAt,
                Math.round(result.elapsedMs / 1000),
                isEacReferenceMethod(result.method)
                ? tr("表记录 {0} 条", result.dbRecords)
                : tr("数据库 {0} 条记录", result.dbRecords),
                result.dbMaxConfidence > 0 ? `（max confidence ${result.dbMaxConfidence}）` : "",
              )}
            </span>
          </div>
          {isEacReferenceMethod(result.method) && (
            <p className="muted">
              {result.referenceDisc !== null ? tr("参考盘「{0}」", result.referenceDisc) : tr("参考盘")}
              {result.fingerprintMatch !== null
                ? tr(" · 参考盘指纹命中 {0} 处", result.fingerprintMatch)
                : ""}
              {result.eacStabilityVerified !== null
                ? result.eacStabilityVerified
                  ? tr(" · 重复读一致")
                  : tr(" · 未做/未通过重复读校验")
                : ""}
              {result.eacTentative === true
                ? tr(" · 未验证（暂定）")
                : result.eacTentative === false
                  ? tr(" · 已交叉验证")
                  : ""}
            </p>
          )}
          <TaskDetails message={result.summary} />
          {result.warnings.length > 0 && (
            <ul className="cd-calibration-warnings">
              {result.warnings.map((warning, index) => (
                <li key={`${index}-${warning}`}>{warning}</li>
              ))}
            </ul>
          )}
          {result.noMatchReason !== null && (
            <p className="hint-line" role="note">
              {tr("未命中（{0}）· {1}", result.noMatchReason.label, result.noMatchReason.message)}
            </p>
          )}
          {result.error !== null && (
            <p className="hint-line" role="alert">
              {tr("校准失败 [{0}] · {1}", result.error.code, result.error.message)}
            </p>
          )}
          {result.candidates.length > 0 && (
            <ul className="cd-calibration-candidates">
              {result.candidates.map((candidate) => (
                <li key={candidate.offset}>
                  <span
                    className={
                      isEacReferenceMethod(result.method)
                        ? candidate.confidence > 0
                          ? "badge ok"
                          : "badge warn"
                        : candidate.arFullTrackVerified
                          ? "badge ok"
                          : "badge warn"
                    }
                  >
                    {isEacReferenceMethod(result.method)
                      ? candidate.confidence > 0
                        ? tr("已交叉验证")
                        : tr("暂定未验证")
                      : candidate.arFullTrackVerified
                        ? tr("AR 复核通过")
                        : tr("未验证")}
                  </span>{" "}
                  <span>{suggestionText(candidate)}</span>
                  {candidate.hits.length > 0 && (
                    <span className="muted">
                      {tr("（匹配音轨 {0}，可信度 {1}）",
                        candidate.hits.map((hit) => hit.trackNumber).join("/"),
                        candidate.hits.map((hit) => hit.recordConfidence).join("/"),
                      )}</span>
                  )}
                  {candidate.warnings.length > 0 && (
                    <span className="muted">；{candidate.warnings.join("；")}</span>
                  )}
                  {((isEacReferenceMethod(result.method) &&
                    (result.status === "unique" || result.status === "multiple")) ||
                    (result.method === "accurate_rip" &&
                      result.status === "unique" && candidate.arFullTrackVerified)) && (
                    <button
                      type="button"
                      className="btn ghost small"
                      onClick={() =>
                        queueApply(
                          candidate.offset,
                          isEacReferenceMethod(result.method)
                            ? "eac_reference_disc_calibration"
                            : "accurate_rip_calibration",
                          result.jobId,
                        )
                      }
                      disabled={busy || disabled}
                      title={tr("把该候选偏移写入设置（需二次确认）")}
                    >
                      {tr("应用该偏移")}
                    </button>
                  )}
                </li>
              ))}
            </ul>
          )}
          {(arResult?.status === "multiple" || arUnverified) && (
            <p className="hint-line" role="status">
              {tr("保存 AR 校准需要通过整轨复核的唯一候选。请开启复核或换一张参考盘后重新扫描。")}
            </p>
          )}
          {result.status === "unique" &&
            isEacReferenceMethod(result.method) &&
            result.candidates[0]?.confidence !== undefined && (
              <p className="hint-line" role="status">
                {result.candidates[0].confidence > 0
                  ? tr("EAC 参考盘：读偏移 {0}{1} 已交叉验证（指纹命中 {2} 处，重复读{3}）。", result.candidates[0].offset >= 0 ? "+" : "", result.candidates[0].offset, result.fingerprintMatch ?? 0, result.eacStabilityVerified === true ? tr("一致") : tr("未校验"))
                  : tr("EAC 参考盘：读偏移 {0}{1} 暂定未验证，请真机复核后再写入。", result.candidates[0].offset >= 0 ? "+" : "", result.candidates[0].offset)}
              </p>
            )}
        </div>
      )}

      {/* ── 二次确认（写入设置）── */}
      {pendingApply !== null && (
        <div className="cd-calibration-confirm" role="group" aria-label={tr("确认写入校准设置")}>
          <p>
            {tr("确认把读偏移")}{" "}
            <strong className="mono">
              {pendingApply.offset >= 0 ? "+" : ""}
              {pendingApply.offset}
            </strong>{" "}
            {tr("写入光驱")} {formatDriveBadge(pendingApply.target.drive)}
            {pendingApply.target.probe?.identity?.model &&
              `（${pendingApply.target.probe.identity.model}）`} {tr("的校准设置（")}
            {pendingApply.origin === "accurate_rip_calibration"
              ? tr("来源：AR 校准")
              : pendingApply.origin === "eac_reference_disc_calibration"
                ? tr("来源：EAC 参考盘校准")
                : tr("来源：手动确认（未验证）")}
            ）？
          </p>
          <p className="muted">{tr("更换光驱后请重新探测。缺少序列号时，同型号设备可能无法区分。")}</p>
          <div className="actions">
            <button
              type="button"
              className="btn primary"
              onClick={() => void applyPending()}
              disabled={busy || disabled}
            >
              {applying ? tr("写入中…") : tr("确认写入")}
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={() => setPendingApply(null)}
              disabled={applying}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}
    </section>
  );
}
