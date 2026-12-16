import { tr } from "../i18n/text.ts";
import { useId, useState } from "react";
import { formatBytes } from "../lib/format";
import { copyText } from "../lib/clipboard";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  KEYDB_MAKEMKV_BACKUP_FILE_NAME,
  KEYDB_UNVERIFIED_BADGE,
  describeDepsError,
  formatKeydbModified,
  keydbBackupSummary,
  keydbMakemkvSummary,
  keydbStatusSummary,
  keydbTargetStatusLabel,
} from "../lib/deps";
import { dialogPickFile } from "../lib/ipc";
import type { KeydbStatusDto } from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";

/** KEYDB 卡片上的操作类型（与按钮 loading 文案对应）。 */
export type KeydbAction = "update" | "import" | "restore";

export interface KeydbSectionProps {
  /** 当前 KEYDB 状态（只读；null = 尚未读取）。 */
  status: KeydbStatusDto | null;
  statusBusy: boolean;
  statusError: string | null;
  /** 是否有任一依赖操作在跑（禁用按钮）。 */
  busy: boolean;
  /** 本卡当前进行的 KEYDB 操作（null = 空闲）。 */
  action: KeydbAction | null;
  /** 本卡最近一次操作失败的错误原文（`[KEYDB_*] 中文说明`）。 */
  error: string | null;
  /** R106：最近一次成功更新但 `.MakeMKV` 同步失败的 warning（aacs 已成功，可复制）。 */
  warning: string | null;
  /** R106：保存「同步到 .MakeMKV」开关失败的错误原文。 */
  syncError: string | null;
  /** R106：开关保存中（禁用开关）。 */
  syncBusy: boolean;
  onRefresh: () => void;
  /** 在线更新社区库（UI 已二次确认；不传 URL——后端固定）。 */
  onUpdate: () => void;
  /** 从本地 zip 导入（仍走同一校验/备份/原子写入）。 */
  onImport: (zipPath: string) => void;
  /** 从 `.bak` 恢复上一次备份。 */
  onRestore: () => void;
  /** R106：切换「同步到 `.MakeMKV`」开关（默认开；失败不阻断 aacs）。 */
  onToggleMakeMkvSync: (enabled: boolean) => void;
  onDismissError: () => void;
  onDismissWarning: () => void;
  onDismissSyncError: () => void;
}

/**
 * KEYDB 卡片内容（R74：一键更新 / 从 zip 导入 / 恢复备份；R106：aacs + `.MakeMKV` 双写）。
 *
 * 纯展示 + 本地 UI 状态（确认框/zip 输入框）；网络/文件操作全部由 `DepsPanel` 通过
 * props 回调发起。社区库无固定哈希 → 常驻黄色「未校验社区数据」徽标。
 *
 * R106：更新/导入/自动更新在语义门禁通过后写 **两个目标**：
 * 1. `%APPDATA%\aacs\KEYDB.cfg`（libaacs/mpv 主路径，旧文件备份 `.bak`）；
 * 2. `%USERPROFILE%\.MakeMKV\KEYDB.cfg`（兜底；独立备份 `KEYDB.cfg.blushift.bak`）。
 * MakeMKV 是否实际读取 KEYDB **未证实**（官方以 LibreDrive/内置密钥为主），此同步仅兼容兜底；
 * `.MakeMKV` 失败只 warning（`[KEYDB_MAKEMKV_SYNC_FAILED]`），aacs 成功仍算更新成功（partial）。
 */
export function KeydbSection({
  status,
  statusBusy,
  statusError,
  busy,
  action,
  error,
  warning,
  syncError,
  syncBusy,
  onRefresh,
  onUpdate,
  onImport,
  onRestore,
  onToggleMakeMkvSync,
  onDismissError,
  onDismissWarning,
  onDismissSyncError,
}: KeydbSectionProps) {
  const { features } = useHostCapabilities();
  const canMutate = features.depsInstall;
  const [updateConfirmOpen, setUpdateConfirmOpen] = useState(false);
  const [restoreConfirmOpen, setRestoreConfirmOpen] = useState(false);
  const [importOpen, setImportOpen] = useState(false);
  const [importZip, setImportZip] = useState("");
  const [copied, setCopied] = useState(false);
  const toast = useToast();
  const inputId = useId();
  const importReady = importZip.trim() !== "";
  const backupHint = keydbBackupSummary(status);
  const canRestore = status?.backupPath != null;
  const syncEnabled = status?.makemkvSyncEnabled ?? true;
  const syncLocked = busy || syncBusy || statusBusy || status === null;

  const copyWarning = () => {
    if (warning === null) return;
    void copyText(warning).then((ok) => {
      setCopied(ok);
      setTimeout(() => setCopied(false), 1500);
    });
  };

  /**
   * 「选择 zip…」：系统文件选择器（`dialog_pick_file`，*.zip）。
   *
   * - 用户取消返回 `null`：不提示、不改值；
   * - 只写回输入框，**不自动导入**（路径校验/备份/原子写/双写流程不变）；
   * - 选择器不可用/路径过长：可复制 toast，仍可手输。
   */
  const pickImportZip = async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择本地 KEYDB zip"),
        filters: [
          { name: tr("KEYDB 压缩包 (*.zip)"), extensions: ["zip"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      setImportZip(picked);
    } catch (pickError) {
      toast.pushError(
        tr("打开文件选择器失败"),
        pickError,
        tr("系统选择器不可用；可手动输入路径。"),
        "user",
      );
    }
  };

  return (
    <div className="keydb-section">
      <div className="keydb-head">
        <span className="badge warn">{tr(KEYDB_UNVERIFIED_BADGE)}</span>
        {status?.stale === true && <span className="badge warn">{tr("超过 180 天未更新")}</span>}
        {status?.found === false && <span className="badge neutral">{tr("未找到")}</span>}
        <span className="card-meta">{keydbStatusSummary(status)}</span>
        <button
          type="button"
          className="btn small ghost"
          disabled={busy || statusBusy}
          onClick={onRefresh}
        >
          {statusBusy ? tr("读取中…") : tr("刷新状态")}
        </button>
      </div>

      <p className="deps-explain">
        {tr("可选的蓝光密钥库，供 libaacs / mpv 在缺少内置密钥时使用。")}
      </p>

      {canMutate ? (
        <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
          <span className="cd-field-label">{tr("同步至 .MakeMKV")}</span>
          <label className="keydb-sync-toggle">
            <input
              type="checkbox"
              checked={syncEnabled}
              disabled={syncLocked}
              onChange={(event) => onToggleMakeMkvSync(event.target.checked)}
            />
            <span>
              {syncBusy
                ? tr("保存中…")
                : syncEnabled
                  ? tr("开启（同步到 .MakeMKV）")
                  : tr("关闭")}
            </span>
          </label>
        </div>
      ) : (
        <div className="capability-note">{tr("KEYDB 更新/导入/恢复仅桌面端可用；当前状态仍可查看。")}</div>
      )}

      <details style={{ marginTop: 2 }}>
        <summary className="muted">{tr("高级（文件位置与备份）")}</summary>
        <dl className="kv deps-card-kv keydb-kv">
          <div className="kv-row">
            <dt>{tr("当前文件")}</dt>
            <dd className="mono deps-path" title={status?.path ?? undefined}>
              {status?.found === true ? (status.path ?? "—") : tr("未找到（可选组件）")}
            </dd>
          </div>
          <div className="kv-row">
            <dt>{tr("大小")}</dt>
            <dd>{status?.size != null ? formatBytes(status.size) : "—"}</dd>
          </div>
          <div className="kv-row">
            <dt>{tr("修改时间")}</dt>
            <dd>{formatKeydbModified(status?.modified ?? null)}</dd>
          </div>
          <div className="kv-row">
            <dt>{tr("密钥/条目行")}</dt>
            <dd>{status?.keyLines != null ? tr("{0} 行", status.keyLines) : "—"}</dd>
          </div>
          <div className="kv-row">
            <dt>{tr("社区库版本")}</dt>
            <dd>{status?.changeDate ?? "—"}</dd>
          </div>
          <div className="kv-row">
            <dt>SHA256</dt>
            <dd
              className="mono deps-checksum"
              title={status?.sha256 ?? undefined}
            >
              {status?.sha256 != null ? tr("{0}…（本地指纹）", status.sha256.slice(0, 16)) : "—"}
            </dd>
          </div>
          <div className="kv-row">
            <dt>{tr("aacs 主目标")}</dt>
            <dd className="mono deps-path" title={status?.aacs.path ?? undefined}>
              {status?.aacs.path ?? tr("无法确定 %APPDATA%")}
              {status != null && (
                <>
                  {" "}
                  <span className="card-meta">
                    {status.aacs.size != null ? `· ${formatBytes(status.aacs.size)}` : ""}
                    {status.aacs.updatedAt != null
                      ? ` · ${formatKeydbModified(status.aacs.updatedAt)}`
                      : ""}
                    {` · ${keydbTargetStatusLabel(status.aacs.status)}`}
                  </span>
                </>
              )}
            </dd>
          </div>
          <div className="kv-row">
            <dt>{tr(".MakeMKV 副本")}</dt>
            <dd className="mono deps-path" title={status?.makemkv.path ?? undefined}>
              {status?.makemkv.path ?? tr("无法确定 %USERPROFILE%")}
              {status != null && (
                <>
                  {" "}
                  <span className="card-meta">
                    {keydbMakemkvSummary(status)}
                    {status.makemkv.backupPath != null
                      ? tr(" · 备份 {0}", KEYDB_MAKEMKV_BACKUP_FILE_NAME)
                      : ""}
                  </span>
                </>
              )}
            </dd>
          </div>
          <div className="kv-row">
            <dt>{tr("aacs 备份")}</dt>
            <dd className="mono deps-path" title={status?.backupPath ?? undefined}>
              {backupHint ?? tr("尚无备份（首次更新时自动创建 KEYDB.cfg.bak）")}
            </dd>
          </div>
        </dl>

        {status?.scanError != null && (
          <div className="hint-line">{tr("内容校验提示 · {0}", status.scanError)}</div>
        )}

        <p className="deps-explain">
          {tr("MakeMKV 是否读取该文件尚未证实，此同步仅作兼容兜底。")}
        </p>
      </details>

      {statusError !== null && (
        <ErrorNote
          title={tr("读取 KEYDB 状态失败")}
          message={statusError}
          hint={describeDepsError(statusError)}
          onDismiss={onRefresh}
        />
      )}

      {error !== null && (
        <ErrorNote
          title={action === "restore" ? tr("恢复备份失败") : tr("KEYDB 更新失败")}
          message={error}
          hint={describeDepsError(error)}
          onDismiss={onDismissError}
        />
      )}

      {syncError !== null && (
        <ErrorNote
          title={tr("保存 MakeMKV 同步设置失败")}
          message={syncError}
          hint={describeDepsError(syncError)}
          onDismiss={onDismissSyncError}
        />
      )}

      {warning !== null && (
        <div className="hint-line keydb-sync-warning" role="status">
          <span>{warning}</span>
          <button type="button" className="btn small ghost" onClick={copyWarning}>
            {copied ? tr("已复制") : tr("复制错误")}
          </button>
          <button type="button" className="btn small ghost" onClick={onDismissWarning}>
            {tr("关闭提示")}
          </button>
        </div>
      )}

      {canMutate && (
      <div className="deps-actions keydb-actions">
        <button
          type="button"
          className="btn small primary"
          disabled={busy}
          onClick={() => {
            setRestoreConfirmOpen(false);
            setUpdateConfirmOpen(true);
          }}
        >
          {action === "update" ? tr("更新中…") : tr("更新 KEYDB")}
        </button>
        <button
          type="button"
          className="btn small ghost"
          disabled={busy}
          aria-expanded={importOpen}
          onClick={() => {
            setUpdateConfirmOpen(false);
            setImportOpen((open) => !open);
          }}
        >
          {importOpen ? tr("收起 zip 导入") : tr("从 zip 导入…")}
        </button>
        <button
          type="button"
          className="btn small"
          disabled={busy || !canRestore}
          title={
            canRestore
              ? tr("用备份恢复标准密钥文件（不改写 .MakeMKV 副本）")
              : tr("尚无备份")
          }
          onClick={() => {
            setUpdateConfirmOpen(false);
            setRestoreConfirmOpen(true);
          }}
        >
          {action === "restore" ? tr("恢复中…") : tr("恢复备份")}
        </button>
      </div>
      )}

      {/* 「更新 KEYDB」二次确认：覆盖 aacs 主路径 + 兜底同步 .MakeMKV（各自先备份）。 */}
      {updateConfirmOpen && (
        <div className="deps-confirm" role="alertdialog" aria-label={tr("确认更新 KEYDB")}>
          <div className="deps-confirm-title">
            {tr("确认更新 KEYDB？（会先备份，再覆盖现有文件）")}
          </div>
          <p className="muted">
            {tr("将从社区库下载最新 KEYDB，先备份再覆盖系统标准密钥文件；该社区数据无固定校验值。")}
          </p>
          <div className="deps-confirm-actions">
            <button
              type="button"
              className="btn small primary"
              disabled={busy}
              onClick={() => {
                setUpdateConfirmOpen(false);
                onUpdate();
              }}
            >
              {action === "update" ? tr("下载中…") : tr("确认更新")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              onClick={() => setUpdateConfirmOpen(false)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {/* 「恢复备份」二次确认（不联网；只回滚 aacs 标准路径）。 */}
      {restoreConfirmOpen && canRestore && (
        <div className="deps-confirm" role="alertdialog" aria-label={tr("确认恢复 KEYDB 备份")}>
          <div className="deps-confirm-title">{tr("确认从备份恢复 KEYDB？")}</div>
          <p className="muted">
            {tr("用备份 {0} 覆盖{1}。备份将保留，可再次恢复。",
              status?.backupPath,
              status?.managedPath != null ? ` ${status.managedPath}` : tr("标准密钥文件"),
            )}
          </p>
          <div className="deps-confirm-actions">
            <button
              type="button"
              className="btn small danger"
              disabled={busy}
              onClick={() => {
                setRestoreConfirmOpen(false);
                onRestore();
              }}
            >
              {action === "restore" ? tr("恢复中…") : tr("确认恢复")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              onClick={() => setRestoreConfirmOpen(false)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {/* 从本地 zip 导入（离线；仍强制白名单/语义校验/备份/原子写 + 双写）。 */}
      {importOpen && (
        <div className="deps-offline">
          <label className="deps-offline-label" htmlFor={inputId}>
            {tr("KEYDB zip 路径")}
          </label>
          <input
            id={inputId}
            className="deps-input"
            type="text"
            value={importZip}
            spellCheck={false}
            autoComplete="off"
            placeholder="D:\downloads\keydb_eng.zip"
            onChange={(event) => setImportZip(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !busy && importReady) {
                onImport(importZip.trim());
              }
            }}
          />
          <div className="deps-offline-actions">
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              onClick={() => void pickImportZip()}
              title={tr("选择本地 KEYDB zip")}
            >
              {tr("选择 zip…")}
            </button>
            <button
              type="button"
              className="btn small"
              disabled={busy || !importReady}
              onClick={() => onImport(importZip.trim())}
            >
              {action === "import" ? tr("导入中…") : tr("从 zip 导入")}
            </button>
            <span className="card-meta">{tr("导入前会校验内容并自动备份。")}</span>
          </div>
        </div>
      )}
    </div>
  );
}
