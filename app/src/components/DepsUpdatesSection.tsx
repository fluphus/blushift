import { tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useId, useMemo, useState } from "react";
import { formatBytes, formatTime } from "../lib/format";
import {
  DIGEST_SOURCE_LABELS,
  UPDATE_CHANNEL_LABELS,
  describeUpdateError,
  formatSha256Short,
  isCancelledInstallError,
  latestInstallAvailability,
  smokeCheckBadgeClass,
  smokeCheckLabel,
  summarizeSmoke,
  summarizeUpdates,
  updateErrorKindLabel,
  updateItemStatus,
} from "../lib/deps";
import { depsCheckUpdates, depsInstallLatest, depsSetUpdateChannel, toErrorMessage } from "../lib/ipc";
import type {
  DepsLatestInstallResultDto,
  DepsStatusDto,
  DepsSmokeReport,
  DepsUpdateChannel,
  DepsUpdateItem,
  DepsUpdatesDto,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";

const LATEST_RISK_TEXT =
  "上游新版本可能破坏 BD-J 菜单或 CD 抓取；安装失败会保留原版本，可随时回滚。";

export interface DepsUpdatesSectionProps {
  /** 与运行环境的托管安装使用同一平台限制。 */
  flacPackage: boolean;
  /** `deps_status`（提供当前频道与安装状态）；null = 尚未读取。 */
  status: DepsStatusDto | null;
  /** 是否有安装/部署/回滚任务在跑（禁用按钮）。 */
  busy: boolean;
  /** 本区域的异步操作（检查/切频道/latest 安装）开始/结束（父级用于全局互斥）。 */
  onBusyChange: (busy: boolean) => void;
  /** 状态变化后刷新 deps_status + probe_environment。 */
  onRefresh: () => void;
}

/** 待确认的 latest 下载（上游没有官方 digest：先展示实际 SHA256 再让用户确认）。 */
interface PendingLatest {
  componentId: string;
  version: string;
  actualSha256: string;
  bytes: number;
  usedUrl: string;
  assetName: string | null;
  message: string;
}

/**
 * 依赖页「更新检查 / 更新频道 / latest 实验安装 / 回滚入口」区块（R68）。
 *
 * - 顶部「检查更新」按钮：只读检查上游（不安装）；离线/限流显示结构化诊断条；
 * - 频道切换：stable 直接切；latest 需在此二次确认（展示风险文案 + 勾选）；
 * - 更新列表：当前/最新/来源/digest/是否实验；latest 频道下可逐个安装；
 * - 无官方 digest 的资产：先展示实际 SHA256 → 用户勾选「信任本次下载」→ 才安装；
 * - 安装结果展示兼容性冒烟逐项结果；失败可复制错误。
 */
export function DepsUpdatesSection({
  status,
  flacPackage,
  busy,
  onBusyChange,
  onRefresh,
}: DepsUpdatesSectionProps) {
  const toast = useToast();
  const [allUpdates, setUpdates] = useState<DepsUpdatesDto | null>(null);
  const updates = useMemo(() => !allUpdates || flacPackage ? allUpdates : {
    ...allUpdates, items: allUpdates.items.filter((item) => item.componentId !== "flac"),
  }, [allUpdates, flacPackage]);
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState<string | null>(null);
  const [channelConfirmOpen, setChannelConfirmOpen] = useState(false);
  const [channelRiskChecked, setChannelRiskChecked] = useState(false);
  const [channelBusy, setChannelBusy] = useState(false);
  const [channelError, setChannelError] = useState<string | null>(null);
  const [latestId, setLatestId] = useState<string | null>(null);
  const [latestError, setLatestError] = useState<{ componentId: string; message: string } | null>(null);
  const [pending, setPending] = useState<PendingLatest | null>(null);
  const [trustChecked, setTrustChecked] = useState(false);
  const [lastInstalled, setLastInstalled] = useState<{
    componentId: string;
    displayName: string;
    version: string;
    smoke: DepsSmokeReport | null;
    message: string;
  } | null>(null);
  const riskCheckId = useId();
  const trustCheckId = useId();

  const channel: DepsUpdateChannel = status?.updateChannel ?? "stable";
  const summary = useMemo(() => summarizeUpdates(updates), [uiLanguage(), updates]);
  const anyBusy = checking || channelBusy || latestId !== null;

  const beginBusy = useCallback(() => onBusyChange(true), [onBusyChange]);
  const endBusy = useCallback(() => onBusyChange(false), [onBusyChange]);

  const loadUpdates = useCallback(
    async (force: boolean) => {
      if (checking || latestId !== null) return;
      setChecking(true);
      beginBusy();
      setCheckError(null);
      try {
        const next = await depsCheckUpdates(force);
        setUpdates(next);
      } catch (error) {
        setCheckError(toErrorMessage(error));
      } finally {
        setChecking(false);
        endBusy();
      }
    },
    [beginBusy, checking, endBusy, latestId],
  );

  const applyChannel = useCallback(
    async (next: DepsUpdateChannel, confirmed: boolean) => {
      if (channelBusy) return;
      setChannelBusy(true);
      beginBusy();
      setChannelError(null);
      try {
        const result = await depsSetUpdateChannel(next, confirmed);
        toast.push({
          source: "user",
          kind: result.experimental ? "warn" : "success",
          title: tr("更新频道"),
          message: result.message,
        });
        setChannelConfirmOpen(false);
        setChannelRiskChecked(false);
        onRefresh();
      } catch (error) {
        setChannelError(toErrorMessage(error));
      } finally {
        setChannelBusy(false);
        endBusy();
      }
    },
    [beginBusy, channelBusy, endBusy, onRefresh, toast],
  );

  const runLatestInstall = useCallback(
    async (item: DepsUpdateItem, trustSha256: string | null) => {
      if (latestId !== null || busy) return;
      setLatestId(item.componentId);
      setLatestError(null);
      beginBusy();
      let installed = false;
      try {
        const result: DepsLatestInstallResultDto = await depsInstallLatest(
          item.componentId,
          trustSha256,
        );
        if (result.status === "needsConfirmation") {
          setPending({
            componentId: result.componentId,
            version: result.version,
            actualSha256: result.actualSha256 ?? result.sha256 ?? "",
            bytes: result.bytes ?? 0,
            usedUrl: result.usedUrl ?? item.latestUrl ?? "",
            assetName: result.assetName,
            message: result.message,
          });
          setTrustChecked(false);
          setLatestError(null);
          return;
        }
        // 已安装：展示冒烟结果，刷新状态/探测。
        installed = true;
        setPending(null);
        setLastInstalled({
          componentId: result.componentId,
          displayName: item.displayName,
          version: result.version,
          smoke: result.smoke,
          message: result.message,
        });
        toast.push({ source: "task", kind: "warn", title: tr("实验频道安装完成"), message: result.message });
        onRefresh();
      } catch (error) {
        setLatestError({ componentId: item.componentId, message: toErrorMessage(error) });
      } finally {
        setLatestId(null);
        endBusy();
        // 安装成功后强制刷新更新列表（显示最新「已最新」状态）；放到 finally 里避免
        // 上面 `latestId` 尚未清空导致 loadUpdates 的防重入提前返回。
        if (installed) void loadUpdates(true);
      }
    },
    [beginBusy, busy, endBusy, latestId, loadUpdates, onRefresh, toast],
  );

  const checkingText = checking
    ? tr("正在检查上游最新版本…")
    : updates === null
      ? tr("尚未检查更新")
      : tr("检查时间 {0}{1}", formatTime(new Date(updates.checkedAt)), updates.fromCache ? tr("（24h 内缓存）") : "");

  return (
    <section className="card deps-updates" aria-label={tr("依赖更新检查与实验频道")}>
      <div className="card-head">
        <h2 className="card-title">{tr("更新检查与实验频道")}</h2>
        <div className="card-head-actions">
          <button
            type="button"
            className="btn small"
            onClick={() => void loadUpdates(updates !== null)}
            disabled={anyBusy || busy}
            title={updates === null ? tr("检查上游版本") : tr("忽略 24h 缓存，强制刷新")}
          >
            {checking ? tr("检查中…") : updates === null ? tr("检查更新") : tr("强制刷新")}
          </button>
        </div>
      </div>

      <div className="deps-channel-row" role="group" aria-label={tr("更新频道")}>
        <span className="deps-channel-label">{tr("更新频道：")}</span>
        <button
          type="button"
          className={`btn small ${channel === "stable" ? "primary" : "ghost"}`}
          aria-pressed={channel === "stable"}
          disabled={anyBusy || busy || channel === "stable"}
          onClick={() => void applyChannel("stable", false)}
        >
          {tr("稳定（默认）")}
        </button>
        <button
          type="button"
          className={`btn small ${channel === "latest" ? "primary" : "ghost"}`}
          aria-pressed={channel === "latest"}
          disabled={anyBusy || busy}
          onClick={() => {
            if (channel === "latest") return;
            setChannelConfirmOpen(true);
            setChannelRiskChecked(false);
            setChannelError(null);
          }}
        >
          {tr("实验（latest）")}
        </button>
        <span className="card-meta">
          {tr("当前 · {0}", UPDATE_CHANNEL_LABELS[channel])}
        </span>
      </div>

      {channel === "latest" && (
        <div className="deps-latest-banner" role="note">
          <strong>{tr("实验频道已开启")}</strong>
          <div>{tr(LATEST_RISK_TEXT)}</div>
        </div>
      )}

      {/* latest 频道二次确认（开启风险） */}
      {channelConfirmOpen && channel !== "latest" && (
        <div className="deps-confirm" role="alertdialog" aria-label={tr("确认开启 latest 实验频道")}>
          <div className="deps-confirm-title">{tr("确认开启 latest 实验频道？")}</div>
          <p className="muted">{tr(LATEST_RISK_TEXT)}</p>
          <label className="check-row" htmlFor={riskCheckId}>
            <input
              id={riskCheckId}
              type="checkbox"
              checked={channelRiskChecked}
              onChange={(event) => setChannelRiskChecked(event.target.checked)}
            />{" "}
            {tr("我已了解风险：实验版本可能破坏 BD-J 菜单或 CD 抓取")}
          </label>
          <div className="deps-confirm-actions">
            <button
              type="button"
              className="btn small danger"
              disabled={!channelRiskChecked || channelBusy}
              onClick={() => void applyChannel("latest", true)}
            >
              {channelBusy ? tr("切换中…") : tr("仍然开启 latest")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={channelBusy}
              onClick={() => setChannelConfirmOpen(false)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {channelError !== null && (
        <ErrorNote
          title={tr("更新频道切换失败")}
          message={channelError}
          hint={tr("开启 latest 需勾选风险确认。")}
          onDismiss={() => setChannelError(null)}
        />
      )}
      {status?.settingsError != null && (
        <ErrorNote
          title={tr("更新频道设置读取失败（已回退 stable）")}
          message={status.settingsError}
          hint={tr("重新选择频道即可修复。")}
        />
      )}
      {checkError !== null && (
        <ErrorNote
          title={tr("检查更新失败")}
          message={checkError}
          hint={tr("可稍后重试。")}
          onDismiss={() => setCheckError(null)}
        />
      )}

      <div className="toolbar-status deps-updates-status" aria-live="polite">
        {checkingText}
        {updates !== null &&
          tr(" · 共 {0} 项，{1} 项可更新{2}", summary.total, summary.updates, summary.failed > 0 ? tr("，{0} 项检查失败", summary.failed) : "")}
      </div>

      {updates?.error != null && (
        <ErrorNote
          title={tr("更新检查异常：{0}", updateErrorKindLabel(updates.error) ?? updates.error.kind)}
          message={updates.error.message}
          hint={describeUpdateError(updates.error)}
        />
      )}

      {updates !== null && updates.notes.length > 0 && (
        <div className="deps-explain">{updates.notes.join("；")}</div>
      )}

      {updates !== null && updates.items.length > 0 && (
        <ul className="deps-update-list" aria-label={tr("可更新组件")}>
          {updates.items.map((item) => {
            const state = updateItemStatus(item);
            const availability = latestInstallAvailability(item, channel);
            const installing = latestId === item.componentId;
            return (
              <li key={item.componentId} className="deps-update-item">
                <div className="deps-update-head">
                  <span className="deps-card-name">{item.displayName}</span>
                  <span className={`badge ${state.badgeClass}`}>{state.label}</span>
                  {channel === "latest" && item.channelEligible && (
                    <span className="badge warn">{tr("实验")}</span>
                  )}
                </div>
                <div className="deps-card-id">
                  {tr("当前 v{0} → 上游 v{1}", item.currentVersion ?? "?", item.latestVersion ?? "?")}
                </div>
                <details style={{ marginTop: 4 }}>
                  <summary className="muted">{tr("更新详情")}</summary>
                  <dl className="kv deps-card-kv">
                    <div className="kv-row">
                      <dt>{tr("组件标识")}</dt>
                      <dd className="mono">{item.componentId}</dd>
                    </div>
                    <div className="kv-row">
                      <dt>{tr("版本来源")}</dt>
                      <dd className="mono deps-path" title={item.source}>
                        {item.source}
                      </dd>
                    </div>
                    <div className="kv-row">
                      <dt>{tr("官方校验值")}</dt>
                      <dd>
                        <span className="mono" title={item.latestDigest ?? tr("上游未提供")}>
                          {formatSha256Short(item.latestDigest)}
                        </span>{" "}
                        <span className="deps-checksum">
                          · {DIGEST_SOURCE_LABELS[item.digestSource]}
                        </span>
                      </dd>
                    </div>
                    {/* R87（E2E F1）：`!= null` 防 `undefined`；旧缓存可能省略该字段。 */}
                    {item.assetName != null && (
                      <div className="kv-row">
                        <dt>{tr("资产文件")}</dt>
                        <dd className="mono deps-path" title={item.assetName}>
                          {item.assetName}
                          {item.assetSize != null ? ` · ${formatBytes(item.assetSize)}` : ""}
                        </dd>
                      </div>
                    )}
                  </dl>
                </details>
                {item.notes !== "" && <p className="deps-note">{item.notes}</p>}
                {item.error != null && (
                  <div className="hint-line">
                    {tr("检查失败（{0}）· {1}", updateErrorKindLabel(item.error) ?? item.error.kind, item.error.message)}
                  </div>
                )}
                <div className="deps-actions">
                  {availability.ready ? (
                    <button
                      type="button"
                      className="btn small primary"
                      disabled={anyBusy || busy}
                      onClick={() => void runLatestInstall(item, null)}
                    >
                      {installing ? tr("安装中…") : tr("安装 latest（实验）")}
                    </button>
                  ) : (
                    <span className="deps-explain">{availability.reason}</span>
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {/* 无官方 digest：实际 SHA256 显式确认（默认拒绝；仅本次生效） */}
      {pending !== null && (
        <div className="deps-confirm deps-latest-confirm" role="alertdialog" aria-label={tr("确认信任本次下载")}>
          <div className="deps-confirm-title">{tr("上游未提供官方校验值")}</div>
          <p className="muted">
            {tr("已下载实验版 v{0}（{1}），上游未提供校验值。确认安装后将保留「未校验」标记。", pending.version, formatBytes(pending.bytes))}
          </p>
          <div className="mono deps-checksum deps-latest-hash" title={pending.actualSha256}>
            {tr("实际 SHA-256 · {0}", pending.actualSha256)}
          </div>
          <label className="check-row" htmlFor={trustCheckId}>
            <input
              id={trustCheckId}
              type="checkbox"
              checked={trustChecked}
              onChange={(event) => setTrustChecked(event.target.checked)}
            />{" "}
            {tr("我已核对哈希，信任本次下载。")}
          </label>
          <div className="deps-confirm-actions">
            <button
              type="button"
              className="btn small danger"
              disabled={!trustChecked || latestId !== null}
              onClick={() => {
                const item = updates?.items.find(
                  (candidate) => candidate.componentId === pending.componentId,
                );
                if (item !== undefined) void runLatestInstall(item, pending.actualSha256);
              }}
            >
              {latestId !== null ? tr("安装中…") : tr("仍然安装（未校验）")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={latestId !== null}
              onClick={() => setPending(null)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {latestError !== null &&
        (isCancelledInstallError(latestError.message) ? (
          // 取消不是失败：与 DepsWizardCard/DepsPanel 一致复用 INSTALL_CANCELLED 判定，
          // 显示中性「已取消」而不是红色「latest 安装失败」。
          <div className="deps-explain" role="status">
            <strong>{tr("latest 安装已取消")}</strong>
            <div>
              {tr("临时文件已清理，已安装版本未受影响。")}
            </div>
            <button
              type="button"
              className="btn small ghost"
              style={{ marginTop: 6 }}
              onClick={() => setLatestError(null)}
            >
              {tr("关闭")}
            </button>
          </div>
        ) : (
          <ErrorNote
            title={tr("latest 安装失败")}
            message={latestError.message}
            hint={tr("已安装版本未受影响；可在依赖卡片中回滚到 stable。")}
            onDismiss={() => setLatestError(null)}
          />
        ))}

      {lastInstalled !== null && lastInstalled.smoke !== null && (
        <div className="deps-smoke" role="note">
          <div className="deps-confirm-title">
            {tr("兼容性检查 · {0} v{1}", lastInstalled.displayName, lastInstalled.version)}
          </div>
          <div className="deps-explain">{summarizeSmoke(lastInstalled.smoke)}</div>
          <ul className="deps-smoke-list">
            {lastInstalled.smoke.checks.map((check) => (
              <li key={check.id} className="deps-smoke-item">
                <span className={`badge ${smokeCheckBadgeClass(check)}`}>
                  {smokeCheckLabel(check)}
                </span>
                <span className="deps-smoke-title">{check.title}</span>
                <span className="deps-smoke-detail">{check.detail}</span>
              </li>
            ))}
          </ul>
          <button
            type="button"
            className="btn small ghost"
            onClick={() => setLastInstalled(null)}
          >
            {tr("收起")}
          </button>
        </div>
      )}

      {updates === null && !checking && (
        <div className="deps-explain">
          {tr("检查更新只查询上游版本与校验值（缓存 24 小时），不会安装。")}
        </div>
      )}
      {updates !== null && updates.items.length === 0 && (
        <div className="empty-state">{tr("没有可检查更新的组件。")}</div>
      )}
    </section>
  );
}
