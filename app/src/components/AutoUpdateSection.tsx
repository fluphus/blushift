import { labels, tr } from "../i18n/text.ts";
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { offsetTableSourceLabel } from "../lib/cd";
import { copyText } from "../lib/clipboard";
import { formatTime } from "../lib/format";
import { autoUpdate, dialogPickFile, toErrorMessage } from "../lib/ipc";
import type {
  AutoUpdateMode,
  AutoUpdateResponseDto,
  AutoUpdateStatusDto,
  CdOffsetsToolDto,
  DriveOffsetsUpdateOutcomeDto,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";

/** 自动更新卡片管理的组件。 */
export type AutoUpdateComponent = "driveOffsets" | "keydb";

export interface AutoUpdateSectionProps {
  /** 本卡片管理的组件（CD 页 = driveOffsets；依赖页 = keydb）。 */
  component: AutoUpdateComponent;
  /** 偏移表被更新/导入/回滚后回调（CD 页刷新工具状态）。 */
  onOffsetsChanged?: () => void;
  /**
   * D14：KEYDB 自动更新可能改写 KEYDB 文件 → 通知依赖页重新读取 KEYDB 文件状态
   * （文件状态只在 KEYDB 卡片展示，必须保持最新）。
   */
  onKeydbChanged?: () => void;
  /** 父级是否繁忙（禁用按钮）。 */
  busy?: boolean;
}

const MODE_LABELS: Record<AutoUpdateMode, string> = labels({
  off: "关闭",
  notify: "仅提醒",
  auto: "自动安装",
});

const INTERVAL_LABELS: Record<number, string> = labels({
  86400: "每 24 小时",
  604800: "每 7 天",
});

function modeLabel(mode: string | null | undefined): string {
  if (mode === "notify") return tr("仅提醒");
  if (mode === "auto") return tr("自动安装");
  return tr("关闭");
}

/**
 * KEYDB / DriveOffsets 自动更新卡片（R93）。
 *
 * - 默认开启（R106：Auto/每 7 天；用户可关闭，关闭后不联网）；
 * - 状态：最近检查/成功时间、来源、记录数/版本、快照日期、错误（可复制）、备份、
 *   KEYDB 的 `.MakeMKV` 兜底同步状态（R106，失败只 warning）；
 * - D3：「立即检查/更新」只作用于**本卡组件**（`auto_update run` 带 `components` 作用域），
 *   不会顺带更新另一个组件；
 * - D14：KEYDB 的文件状态（路径/版本/SHA/记录数/备份/.MakeMKV）只在 KEYDB 卡片展示一次，
 *   本卡 KEYDB 模式只保留自动更新计划/最近检查/错误；DriveOffsets 仍显示生效表与文件位置；
 * - DriveOffsets：额外显示当前生效表（来源/记录数/快照）、「立即更新」「导入官方
 *   DriveOffsets.bin」「回滚备份」；KEYDB 更新/导入/恢复仍走原 KEYDB 卡片按钮；
 * - 所有动作失败保留旧数据（后端保证），错误可复制；不伪造状态。
 */
export function AutoUpdateSection({
  component,
  onOffsetsChanged,
  onKeydbChanged,
  busy = false,
}: AutoUpdateSectionProps) {
  const toast = useToast();
  const [response, setResponse] = useState<AutoUpdateResponseDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [mode, setMode] = useState<AutoUpdateMode>("off");
  const [intervalSecs, setIntervalSecs] = useState<number>(86400);
  const [mirror, setMirror] = useState("");
  const [importPath, setImportPath] = useState("");
  const [confirmRestore, setConfirmRestore] = useState(false);
  const mountedRef = useRef(true);
  const modeId = useId();
  const intervalId = useId();
  const mirrorId = useId();
  const importId = useId();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const applyResponse = useCallback((next: AutoUpdateResponseDto, resetForm = true) => {
    setResponse(next);
    if (resetForm) {
      const status = next.status;
      if (component === "driveOffsets") {
        setMode(status.driveOffsetsMode);
      } else {
        setMode(status.keydbMode);
      }
      setIntervalSecs(status.intervalSecs);
      setMirror(status.driveOffsetsMirror ?? "");
    }
  }, [component]);

  const load = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setLoading(false);
      return;
    }
    setLoading(true);
    setLoadError(null);
    try {
      const next = await autoUpdate({ action: "status" });
      if (!mountedRef.current) return;
      applyResponse(next);
    } catch (error) {
      if (!mountedRef.current) return;
      setLoadError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setLoading(false);
    }
  }, [applyResponse]);

  useEffect(() => {
    void load();
  }, [load]);

  const status: AutoUpdateStatusDto | null = response?.status ?? null;
  const componentState =
    status === null ? null : component === "driveOffsets" ? status.driveOffsets : status.keydb;
  const offsetsTable: CdOffsetsToolDto | null = response?.offsetsTable ?? null;

  const saveSettings = useCallback(async () => {
    if (actionBusy) return;
    setActionBusy(true);
    setActionError(null);
    try {
      const payload =
        component === "driveOffsets"
          ? {
              action: "configure" as const,
              driveOffsetsMode: mode,
              intervalSecs,
              driveOffsetsMirror: mirror.trim() === "" ? null : mirror.trim(),
            }
          : {
              action: "configure" as const,
              keydbMode: mode,
              intervalSecs,
            };
      const next = await autoUpdate(payload);
      if (!mountedRef.current) return;
      applyResponse(next);
      toast.push({ source: "user", kind: "success", message: next.message ?? tr("自动更新设置已保存") });
    } catch (error) {
      if (!mountedRef.current) return;
      setActionError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  }, [actionBusy, applyResponse, component, intervalSecs, mirror, mode, toast]);

  const runNow = useCallback(async () => {
    if (actionBusy) return;
    setActionBusy(true);
    setActionError(null);
    try {
      // D3：只检查/更新本卡片组件（KEYDB 卡不会顺带改写 DriveOffsets，反之亦然）。
      const next = await autoUpdate({ action: "run", force: true, components: [component] });
      if (!mountedRef.current) return;
      applyResponse(next, false);
      const summary = next.run;
      if (summary !== null) {
        // D14：KEYDB 自动更新实际写入后刷新 KEYDB 卡片文件状态（文件状态只在卡片展示一次）。
        if (
          component === "keydb" &&
          summary.results.some((result) => result.component === "keydb" && result.installed)
        ) {
          onKeydbChanged?.();
        }
        const failed = summary.results.some((result) => result.action === "failed");
        toast.push({
          source: "task",
          kind: failed ? "error" : "success",
          message: summary.message,
        });
      }
    } catch (error) {
      if (!mountedRef.current) return;
      setActionError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  }, [actionBusy, applyResponse, component, onKeydbChanged, toast]);

  const importOffsets = useCallback(async () => {
    if (actionBusy) return;
    const trimmed = importPath.trim();
    if (trimmed === "") {
      setActionError(tr("请填写官方 DriveOffsets.bin 的完整路径"));
      return;
    }
    setActionBusy(true);
    setActionError(null);
    try {
      const next = await autoUpdate({ action: "importOffsets", path: trimmed });
      if (!mountedRef.current) return;
      applyResponse(next, false);
      toast.push({ source: "user", kind: "success", message: next.message ?? tr("已导入官方 DriveOffsets.bin") });
      setImportPath("");
      onOffsetsChanged?.();
    } catch (error) {
      if (!mountedRef.current) return;
      setActionError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  }, [actionBusy, applyResponse, importPath, onOffsetsChanged, toast]);

  /**
   * 「选择文件…」：系统文件选择器（`dialog_pick_file`，*.bin）。
   *
   * - 用户取消返回 `null`：不提示、不改值；
   * - 只写回输入框，**不自动导入**（记录数/偏移范围/提交数/重名校验与备份替换流程不变）；
   * - 选择器不可用/路径过长：可复制 toast，仍可手输。
   */
  const pickOffsetsFile = useCallback(async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择官方 DriveOffsets.bin"),
        filters: [
          { name: tr("偏移表文件 (*.bin)"), extensions: ["bin"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      if (!mountedRef.current) return;
      setImportPath(picked);
      if (actionError !== null) setActionError(null);
    } catch (pickError) {
      toast.pushError(
        tr("打开文件选择器失败"),
        pickError,
        tr("系统选择器不可用；可手动输入路径。"),
        "user",
      );
    }
  }, [actionError, toast]);

  const restoreOffsets = useCallback(async () => {
    if (actionBusy) return;
    setConfirmRestore(false);
    setActionBusy(true);
    setActionError(null);
    try {
      const next = await autoUpdate({ action: "restoreOffsets" });
      if (!mountedRef.current) return;
      applyResponse(next, false);
      toast.push({ source: "user", kind: "success", message: next.message ?? tr("已回滚偏移表备份") });
      onOffsetsChanged?.();
    } catch (error) {
      if (!mountedRef.current) return;
      setActionError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  }, [actionBusy, applyResponse, onOffsetsChanged, toast]);

  const disabled = busy || actionBusy || loading;
  const outcome: DriveOffsetsUpdateOutcomeDto | null = response?.offsetsOutcome ?? null;
  const componentLabel = component === "driveOffsets" ? "DriveOffsets" : "KEYDB";
  const lastRun = response?.run ?? null;
  const runForComponent =
    lastRun?.results.find((result) =>
      component === "driveOffsets"
        ? result.component === "driveOffsets"
        : result.component === "keydb",
    ) ?? null;

  return (
    <div className="auto-update-section">
      <div className="auto-update-head">
        <span className={`badge ${componentState?.mode === "auto" ? "ok" : componentState?.mode === "notify" ? "warn" : "neutral"}`}>
          {componentLabel}：{modeLabel(componentState?.mode)}
        </span>
        {componentState?.updateAvailable === true && (
          <span className="badge warn">{tr("有可用更新（未安装）")}</span>
        )}
        {componentState?.notModified === true && (
          <span className="badge neutral">{tr("已是最新")}</span>
        )}
        <span className="card-meta">
          {componentState?.lastCheckedAt != null
            ? tr("上次检查 {0}", formatTime(new Date(componentState.lastCheckedAt)))
            : tr("尚未检查")}
          {componentState?.lastSuccessAt != null
            ? tr(" · 上次成功 {0}", formatTime(new Date(componentState.lastSuccessAt)))
            : ""}
        </span>
        <button
          type="button"
          className="btn small ghost"
          disabled={disabled}
          onClick={() => void load()}
        >
          {loading ? tr("读取中…") : tr("刷新状态")}
        </button>
      </div>

      <p className="deps-explain">
        {component === "driveOffsets"
          ? tr("自动检查官方偏移表；校验通过才替换，旧表保留可回滚。")
          : tr("自动更新 KEYDB 社区库；原文件自动备份，可回滚。")}
      </p>

      <details style={{ marginTop: 2 }}>
        <summary className="muted">{tr("自动更新详情")}</summary>
        <p className="deps-explain">
          {component === "driveOffsets" ? (
            <>
              {tr("官方源：")}<span className="mono">{status?.offsetsSourceUrl ?? "https://www.accuraterip.com/accuraterip/DriveOffsets.bin"}</span>
              {tr("；新表通过记录数、偏移范围与重名检查后才替换，原表备份为")}{" "}
              <span className="mono">.bak</span>。
            </>
          ) : (
            <>
              {tr("更新会做压缩包与内容校验，自动备份后替换；同步开关见上方 KEYDB 卡片。")}
            </>
          )}
        </p>
      </details>

      {(loadError !== null || actionError !== null || response?.storeError != null) && (
        <ErrorNote
          title={tr("自动更新状态/操作失败")}
          message={actionError ?? loadError ?? response?.storeError ?? ""}
          hint={tr("失败会保留原有数据，可重试或改用导入。")}
          onDismiss={() => {
            setLoadError(null);
            setActionError(null);
            setResponse((current) =>
              current === null ? current : { ...current, storeError: null },
            );
          }}
        />
      )}

      {componentState?.lastError != null && (
        <div className="hint-line auto-update-error" role="status">
          <span>{tr("最近一次错误 · {0}", componentState.lastError)}</span>
          {componentState.lastErrorCode != null && (
            <span className="muted">（{componentState.lastErrorCode}）</span>
          )}
          <button
            type="button"
            className="btn small ghost"
            onClick={() => {
              void copyText(componentState.lastError ?? "").then((ok) => {
                toast.push({
                  source: "user",
                  kind: ok ? "success" : "error",
                  message: ok ? tr("错误已复制") : tr("复制失败"),
                });
              });
            }}
          >
            {tr("复制")}
          </button>
        </div>
      )}

      {/* R106：`.MakeMKV` 兜底同步失败（aacs 成功仍算更新成功，只提示可复制 warning）。 */}
      {component === "keydb" && componentState?.makemkvSyncError != null && (
        <div className="hint-line auto-update-error" role="status">
          <span>{componentState.makemkvSyncError}</span>
          <button
            type="button"
            className="btn small ghost"
            onClick={() => {
              void copyText(componentState.makemkvSyncError ?? "").then((ok) => {
                toast.push({
                  source: "user",
                  kind: ok ? "success" : "error",
                  message: ok ? tr("错误已复制") : tr("复制失败"),
                });
              });
            }}
          >
            {tr("复制")}
          </button>
        </div>
      )}

      {/* D14：KEYDB 的文件状态（路径/大小/版本/SHA256/记录数/备份/.MakeMKV 副本）只在
          KEYDB 卡片展示一次；本区只保留自动更新计划、最近检查与错误，避免同一状态两处
          显示不同步。DriveOffsets 的生效表/文件位置仍在本区展示（它没有独立状态卡）。 */}
      {component !== "keydb" && (
        <>
          <dl className="kv deps-card-kv">
            <div className="kv-row">
              <dt>{tr("数据来源")}</dt>
              <dd>
                {componentState?.source != null
                  ? componentState.source === "accurateripBin"
                    ? tr("AccurateRip 官方文件直链")
                    : componentState.source === "accurateripPublicTable"
                      ? tr("AccurateRip 公开表格（后备）")
                      : componentState.source === "officialBinImport"
                        ? tr("导入官方偏移表文件")
                        : componentState.source === "backupRestore"
                          ? tr("备份回滚")
                          : componentState.source
                  : "—"}
              </dd>
            </div>
            <div className="kv-row">
              <dt>{tr("记录数")}</dt>
              <dd>{componentState?.records != null ? componentState.records : "—"}</dd>
            </div>
            <div className="kv-row">
              <dt>{tr("版本/快照日期")}</dt>
              <dd>{componentState?.snapshotDate ?? componentState?.version ?? "—"}</dd>
            </div>
            <div className="kv-row">
              <dt>{tr("当前生效表")}</dt>
              <dd>
                {offsetsTable?.available === true ? (
                  <>
                    {tr("{0} 条记录（来源 {1}{2}{3}）",
                      offsetsTable.entries ?? 0,
                      offsetTableSourceLabel(offsetsTable.origin),
                      offsetsTable.snapshotDate != null
                      ? tr("，快照 {0}", offsetsTable.snapshotDate)
                      : "",
                      offsetsTable.backupAvailable ? tr("，可回滚") : "",
                    )}</>
                ) : (
                  tr("未找到官方偏移表（抓轨读偏移将回退 0 并标注未验证）")
                )}
              </dd>
            </div>
          </dl>

          <details style={{ marginTop: 4 }}>
            <summary className="muted">{tr("文件位置（诊断）")}</summary>
            <dl className="kv deps-card-kv">
              <div className="kv-row">
                <dt>{tr("安装路径")}</dt>
                <dd
                  className="mono deps-path"
                  title={componentState?.installedPath ?? undefined}
                >
                  {componentState?.installedPath ?? "—"}
                </dd>
              </div>
              <div className="kv-row">
                <dt>{tr("可回滚备份")}</dt>
                <dd
                  className="mono deps-path"
                  title={componentState?.backupPath ?? undefined}
                >
                  {componentState?.backupPath ?? tr("无（首次写入，无备份）")}
                </dd>
              </div>
            </dl>
          </details>
        </>
      )}

      {/* 设置表单 */}
      <div className="auto-update-form">
        <label className="auto-update-field" htmlFor={modeId}>
          <span>{tr("更新模式")}</span>
          <select
            id={modeId}
            className="deps-input"
            value={mode}
            disabled={disabled}
            onChange={(event) => setMode(event.target.value as AutoUpdateMode)}
          >
            {(Object.keys(MODE_LABELS) as AutoUpdateMode[]).map((value) => (
              <option key={value} value={value}>
                {MODE_LABELS[value]}
              </option>
            ))}
          </select>
        </label>
        <label className="auto-update-field" htmlFor={intervalId}>
          <span>{tr("检查间隔")}</span>
          <select
            id={intervalId}
            className="deps-input"
            value={intervalSecs}
            disabled={disabled}
            onChange={(event) => setIntervalSecs(Number(event.target.value))}
          >
            {Object.entries(INTERVAL_LABELS).map(([seconds, label]) => (
              <option key={seconds} value={Number(seconds)}>
                {label}
              </option>
            ))}
          </select>
        </label>
        {component === "driveOffsets" && (
          <label className="auto-update-field auto-update-mirror" htmlFor={mirrorId}>
            <span>{tr("自定义 HTTPS 镜像（可选）")}</span>
            <input
              id={mirrorId}
              className="deps-input"
              type="text"
              value={mirror}
              spellCheck={false}
              autoComplete="off"
              placeholder={tr("https://mirror.example.com/DriveOffsets.bin（留空则使用官方源）")}
              disabled={disabled}
              onChange={(event) => setMirror(event.target.value)}
            />
          </label>
        )}
        <div className="auto-update-actions">
          <button
            type="button"
            className="btn small primary"
            disabled={disabled}
            onClick={() => void saveSettings()}
          >
            {actionBusy ? tr("处理中…") : tr("保存设置")}
          </button>
          <button
            type="button"
            className="btn small"
            disabled={disabled}
            onClick={() => void runNow()}
            title={
              component === "driveOffsets"
                ? tr("立即检查官方偏移表")
                : tr("立即检查 KEYDB 社区库")
            }
          >
            {actionBusy ? tr("处理中…") : tr("立即检查/更新")}
          </button>
        </div>
        {mode === "auto" && (
          <p className="hint-line">
            {tr("自动安装会在启动或到期时后台检查并替换；校验失败保留原数据。")}
          </p>
        )}
      </div>

      {runForComponent !== null && (
        <div
          className={`hint-line ${runForComponent.action === "failed" ? "auto-update-warn" : ""}`}
          role="status"
        >
          {runForComponent.action === "failed"
            ? tr("更新失败（{0}）：{1}", runForComponent.errorCode ?? tr("未知错误"), runForComponent.message)
            : `${runForComponent.message}${
                runForComponent.records != null ? tr("（{0} 条）", runForComponent.records) : ""
              }`}
        </div>
      )}

      {outcome !== null && (
        <div className="hint-line" role="status">
          {outcome.message}
          {outcome.previousRecords != null ? tr("；原表 {0} 条", outcome.previousRecords) : ""}
          {outcome.htmlSnapshot != null && (
            <details style={{ marginTop: 4 }}>
              <summary className="muted">{tr("原始快照位置（诊断）")}</summary>
              <span className="mono deps-path">{outcome.htmlSnapshot}</span>
            </details>
          )}
          {outcome.warnings.length > 0 && (
            <ul className="warn-list">
              {outcome.warnings.map((warning) => (
                <li key={warning}>{warning}</li>
              ))}
            </ul>
          )}
        </div>
      )}

      {component === "driveOffsets" && (
        <div className="auto-update-extra">
          <div className="deps-offline">
            <label className="deps-offline-label" htmlFor={importId}>
              {tr("导入官方偏移表文件（完整路径）")}
            </label>
            <input
              id={importId}
              className="deps-input"
              type="text"
              value={importPath}
              spellCheck={false}
              autoComplete="off"
              placeholder="D:\downloads\DriveOffsets.bin"
              disabled={disabled}
              onChange={(event) => setImportPath(event.target.value)}
            />
            <div className="deps-offline-actions">
              <button
                type="button"
                className="btn small ghost"
                disabled={disabled}
                onClick={() => void pickOffsetsFile()}
                title={tr("选择 DriveOffsets.bin")}
              >
                {tr("选择文件…")}
              </button>
              <button
                type="button"
                className="btn small"
                disabled={disabled || importPath.trim() === ""}
                onClick={() => void importOffsets()}
              >
                {actionBusy ? tr("处理中…") : tr("导入偏移表")}
              </button>
              <button
                type="button"
                className="btn small"
                disabled={disabled || offsetsTable?.backupAvailable !== true}
                title={
                  offsetsTable?.backupAvailable === true
                    ? tr("用上一次的备份表恢复（保留备份）")
                    : tr("尚无可回滚备份")
                }
                onClick={() => setConfirmRestore(true)}
              >
                {tr("回滚偏移表备份")}
              </button>
            </div>
          </div>
          {confirmRestore && (
            <div className="deps-confirm" role="alertdialog" aria-label={tr("确认回滚偏移表备份")}>
              <div className="deps-confirm-title">{tr("确认从备份回滚 DriveOffsets 表？")}</div>
              <p className="muted">
                {tr("将用上一次备份的偏移表替换当前表，备份保留（可重复回滚）。")}
              </p>
              <div className="deps-confirm-actions">
                <button
                  type="button"
                  className="btn small danger"
                  disabled={disabled}
                  onClick={() => void restoreOffsets()}
                >
                  {tr("确认回滚")}
                </button>
                <button
                  type="button"
                  className="btn small ghost"
                  disabled={disabled}
                  onClick={() => setConfirmRestore(false)}
                >
                  {tr("取消")}
                </button>
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
