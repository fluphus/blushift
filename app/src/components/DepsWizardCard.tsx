import { labels, tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { useId, useState } from "react";
import type { ReactNode } from "react";
import { PROBE_STATE_LABELS, formatBytes } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  ACQUISITION_LABELS,
  COMPONENT_SOURCE_LABELS,
  KEYDB_UNVERIFIED_BADGE,
  NON_BUNDLED_BADGE,
  NON_BUNDLED_VENDOR_KINDS,
  NON_BUNDLED_VENDOR_PREFIX,
  PROGRESS_PHASE_LABELS,
  TRUST_MODE_LABELS,
  componentStateBadgeClass,
  componentStateLabel,
  describeDepsError,
  describeErrorKind,
  displayProgressPercent,
  errorKindLabel,
  findVendorLinks,
  installActionLabel,
  isBundledComponent,
  isCancelledInstallError,
  isExperimentalComponent,
  isNonBundledId,
  isUnverifiedOverride,
  requiresPinnedTool,
} from "../lib/deps";
import type { DeployAvailability, InstallDiagnostic, WizardCard } from "../lib/deps";
import { dialogPickFile } from "../lib/ipc";
import type { DepsProgressEvent, KeydbStatusDto, VendorLinkKind, VendorLinksEntry } from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { KeydbSection } from "./KeydbSection";
import type { KeydbAction } from "./KeydbSection";
import { VendorLinkActions } from "./VendorLinkActions";
import { useToast } from "./Toast";

/** 卡片上的一句话来源说明。 */
const NON_BUNDLED_SUMMARY = labels({
  libmmbd: "从本机 MakeMKV 目录复制 libmmbd64.dll。",
  keydb: "社区密钥库，写入系统标准密钥目录。",
  redumper: "用于 PS1 / PS2 原盘备份，自动选择当前系统的发行包。",
  makemkv: "外部软件，需自行安装（UHD / AACS2 需 ≥ v2.0.0）。",
  webview2: "Windows 系统运行时，通常已预装。",
} as const);

const PROBE_ONLY_SUMMARY: Record<string, string> = labels({
  makemkv: "外部软件，需自行安装；安装后点「重新检测」。",
  webview2: "Windows 系统运行时，通常已预装。",
});

/** 不随包组件卡片的官方入口/来源说明（URL 来自 `vendor_links` 快照，本文件不硬编码 URL）。 */
interface NonBundledProps {
  componentId: string;
  links: VendorLinksEntry[] | null;
  onOpenVendorLink: (componentId: string, kind: VendorLinkKind) => void;
}

/** 卡片头部徽标：「不随包分发」。 */
function NonBundledBadge({ componentId }: { componentId: string }) {
  if (!isNonBundledId(componentId)) return null;
  return <span className="badge neutral">{tr(NON_BUNDLED_BADGE)}</span>;
}

/**
 * 卡片内嵌官方获取入口 + 来源/分发边界说明。
 *
 * - 入口用 compact 形态（一行小按钮 + 可折叠 URL），放在名称/版本行附近；
 * - 按钮只调用 `onOpenVendorLink`（后端白名单 → 系统浏览器）或复制链接，**不下载/安装**；
 * - `links` 尚未加载 / 该 id 没有对应链接时不渲染入口，但来源说明仍保留。
 */
function NonBundledBlock({ componentId, links, onOpenVendorLink }: NonBundledProps) {
  if (!isNonBundledId(componentId)) return null;
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 4, marginTop: 4 }}>
      <CardVendorLinks componentId={componentId} links={links} onOpen={onOpenVendorLink} />
      <p className="deps-note">{NON_BUNDLED_SUMMARY[componentId]}</p>
    </div>
  );
}

/** 单个不随包组件的 compact 官方入口（无对应 vendor_links 条目不渲染）。 */
function CardVendorLinks({
  componentId,
  links,
  onOpen,
}: {
  componentId: string;
  links: VendorLinksEntry[] | null;
  onOpen: NonBundledProps["onOpenVendorLink"];
}) {
  if (!isNonBundledId(componentId)) return null;
  const entry = findVendorLinks(links, componentId);
  if (entry === null) return null;
  return (
    <VendorLinkActions
      entry={entry}
      kinds={NON_BUNDLED_VENDOR_KINDS[componentId]}
      onOpen={onOpen}
      labelPrefix={NON_BUNDLED_VENDOR_PREFIX[componentId]}
      compact
    />
  );
}

/** R74/R106：KEYDB 卡片专属状态/动作（`DepsPanel` 持有；其它卡片传 `null`）。 */
export interface KeydbCardState {
  status: KeydbStatusDto | null;
  statusBusy: boolean;
  statusError: string | null;
  action: KeydbAction | null;
  error: string | null;
  /** R106：aacs 成功但 `.MakeMKV` 同步失败的 warning（partial；可复制）。 */
  warning: string | null;
  /** R106：保存 `.MakeMKV` 同步开关失败的错误原文。 */
  syncError: string | null;
  /** R106：同步开关保存中。 */
  syncBusy: boolean;
  onUpdate: () => void;
  onImport: (zipPath: string) => void;
  onRestore: () => void;
  /** R106：切换「同步到 .MakeMKV」开关。 */
  onToggleMakeMkvSync: (enabled: boolean) => void;
  onDismissError: () => void;
  onDismissWarning: () => void;
  onDismissSyncError: () => void;
}

export interface DepsWizardCardProps {
  card: WizardCard;
  /** 本组件最近一条 live 进度事件（null = 无）。 */
  progress: DepsProgressEvent | null;
  /** 是否有任一安装/部署任务在跑（禁用按钮）。 */
  busy: boolean;
  /** 本卡是否是当前操作（用于显示进度条）。 */
  active: "install" | "deploy" | "rollback" | null;
  /**
   * 本卡对应的安装任务是否可取消（安装/latest 进行中为 true；部署/回滚不支持取消）。
   * 注意：`busy` 时取消按钮仍可用（这是本卡唯一在 busy 下可点的操作）。
   */
  cancellable: boolean;
  /** 已发出取消请求、正在等待安装任务在检查点退出（不伪造「已取消」）。 */
  cancelling: boolean;
  /** 请求取消当前安装（`deps_cancel_install`；结果由 `DepsPanel` 提示）。 */
  onCancelInstall: () => void;
  /** 本卡最近一次操作的诊断数据与原始说明。 */
  failure: (InstallDiagnostic & { message: string }) | null;
  /** LibMMBD 部署前置条件（仅 libmmbd 卡片使用）。 */
  deployAvailability: DeployAvailability;
  /** R74：KEYDB 卡片专属状态/动作（仅 keydb 卡片使用，其余为 null）。 */
  keydb: KeydbCardState | null;
  /**
   * `vendor_links` 快照（null = 尚未加载）：不随包组件（libmmbd / KEYDB / MakeMKV /
   * WebView2）卡片据此直接展示 compact 官方获取入口；URL 不硬编码。
   */
  vendorLinks: VendorLinksEntry[] | null;
  /** 打开官方链接（后端白名单 + 系统默认浏览器；不下载/不安装）。 */
  onOpenVendorLink: (componentId: string, kind: VendorLinkKind) => void;
  /** 卡片内附加区块（KEYDB 自动更新设置；避免在页面上出现第二张 KEYDB 卡）。 */
  extra?: ReactNode;
  /** `overrideSha256`（R67）：仅离线导入二次确认后传入，在线安装恒为 null。 */
  onInstall: (offlineZip: string | null, overrideSha256?: string | null) => void;
  onDeploy: () => void;
  /** R68：回滚 latest 实验安装到 stable 版本（原子；不重新下载）。 */
  onRollback: () => void;
  onRefresh: () => void;
  onDismissError: () => void;
}

/**
 * 依赖向导单卡（安装器组件 + 只探测组件两种形态）。
 *
 * 只做展示与本地 UI 状态（离线 zip 输入框开合/文本）；网络/文件操作全部由
 * `DepsPanel` 通过 props 回调发起（本组件单测不可达，纯展示层保持简单）。
 */
export function DepsWizardCard(props: DepsWizardCardProps) {
  const { card } = props;
  return card.kind === "installer" ? (
    <InstallerCard {...props} card={card} />
  ) : (
    <ProbeOnlyCard {...props} card={card} />
  );
}

type InstallerCardProps = DepsWizardCardProps & {
  card: Extract<WizardCard, { kind: "installer" }>;
};

function InstallerCard({
  card,
  progress,
  busy,
  active,
  cancellable,
  cancelling,
  failure,
  deployAvailability,
  keydb,
  vendorLinks,
  onOpenVendorLink,
  extra,
  onInstall,
  onDeploy,
  onRollback,
  onCancelInstall,
  onRefresh,
  onDismissError,
}: InstallerCardProps) {
  const { component, probe } = card;
  const toast = useToast();
  const { features } = useHostCapabilities();
  const canInstall = features.depsInstall;
  /** R74：KEYDB 走专属卡片（一键更新/zip 导入/恢复备份），不参与通用安装按钮。 */
  const isKeydb = component.id === "keydb";
  const requiresPin = requiresPinnedTool(component.id);
  const error = failure?.message ?? null;
  const [offlineOpen, setOfflineOpen] = useState(false);
  const [offlineZip, setOfflineZip] = useState("");
  /** R67 受控覆盖二次确认：仅在离线文件 SHA256 不符且用户手动勾选后才允许提交。 */
  const [approved, setApproved] = useState<InstallDiagnostic["offline"]>();
  /** R68：回滚到 stable 的二次确认（默认折叠；点击后才显示确认按钮）。 */
  const [rollbackConfirmOpen, setRollbackConfirmOpen] = useState(false);
  const inputId = useId();
  const overrideCheckId = useId();

  const bundled = isBundledComponent(component);
  const stateLabel = componentStateLabel(component);
  const badgeClass = componentStateBadgeClass(component);
  const percent = displayProgressPercent(component, progress);
  const installBusy = busy && active === "install";
  const deployBusy = busy && active === "deploy";
  const rollbackBusy = busy && active === "rollback";
  const activeLabel = active === "deploy" ? tr("部署") : active === "rollback" ? tr("回滚") : tr("安装");
  const offlineReady = offlineZip.trim() !== "";
  /** 用户受控覆盖安装（未校验）——常驻黄色徽标 + 说明。 */
  const unverified = isUnverifiedOverride(component);
  /** R68：实验频道（latest）安装——常驻黄色「实验」徽标 + 回滚入口。 */
  const experimental = isExperimentalComponent(component);
  const rollbackHint =
    component.previousVersion !== null
      ? tr("可回滚到 v{0}（不重新下载）。", component.previousVersion)
      : tr("首次安装即 latest，可切回 stable 后重装。");
  /**
   * R67：离线导入时后端在 SHA256 不符的错误里给出「实际文件哈希」，前端据此展示
   * 「高级：仍然使用此本地文件」入口（默认折叠在离线安装区内，需二次勾选确认）。
   * 不提供任何「在线跳过校验」入口。
   */
  const candidate = failure?.offline;
  const overrideCandidate = candidate && candidate.path === offlineZip.trim() ? candidate.sha256 : null;
  const overrideChecked = candidate !== undefined && candidate === approved;
  const diagnosisKind = failure?.errorKind ?? component.errorKind;
  function changeOfflineZip(path: string) {
    setOfflineZip(path);
    setApproved(undefined);
    if (candidate) onDismissError();
  }
  const diagnosisTitle = errorKindLabel(diagnosisKind);
  const diagnosisHint = describeErrorKind(diagnosisKind);
  /** 取消不是失败：错误码 `[INSTALL_CANCELLED]` 用中性标题/说明，不显示红色「安装失败」。 */
  const cancelledNow = isCancelledInstallError(error);
  const cancelledBefore = isCancelledInstallError(component.error);

  /**
   * 离线 zip「浏览…」：取消 = null（不提示、不报错）；只写回输入框路径。
   *
   * **不自动安装**：仍由用户点「从 zip 安装」，后端固定 SHA256 校验、受控覆盖二次确认
   * 与进度流程完全不变；换文件时重置上一文件的「未校验仍安装」勾选。
   */
  const browseOfflineZip = async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择离线依赖包"),
        filters: [
          { name: tr("ZIP 压缩包 (*.zip)"), extensions: ["zip"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      changeOfflineZip(picked);
    } catch (pickerError) {
      toast.pushError(
        tr("打开文件选择器失败"),
        pickerError,
        tr("系统选择器不可用；可手动输入路径。"),
        "user",
      );
    }
  };

  const unsupportedReason = component.installable
    ? null
    : isKeydb
      ? null
      : component.acquisition === "from-archive"
        ? tr("随 mpv 安装包一起解压，无需单独安装。")
        : component.acquisition === "copy-from-user"
          ? null
          : component.acquisition === "remote-data"
            ? tr("该组件在下方 KEYDB 区单独更新。")
            : tr("暂不支持自动安装。");

  return (
    <li className="deps-card">
      <div className="deps-card-head">
        <span className="deps-card-name">{component.label}</span>
        <span className={`badge ${badgeClass}`}>{stateLabel}</span>
        <NonBundledBadge componentId={component.id} />
        {isKeydb && <span className="badge warn">{tr(KEYDB_UNVERIFIED_BADGE)}</span>}
        {experimental && <span className="badge warn">{tr("实验（latest）")}</span>}
        {experimental && component.verified === false && (
          <span className="badge warn">{tr("未校验（无官方校验值）")}</span>
        )}
        {unverified && <span className="badge warn">{tr("未校验（自定义文件）")}</span>}
      </div>
      {/* 版本/已安装合并为一行，避免同一张卡片重复两行版本信息。 */}
      <div className="deps-card-id">
        {tr("版本 {0} · 已安装 {1}{2}",
          component.version !== null ? `v${component.version}` : "—",
          component.installedVersion ?? "—",
          experimental || component.channel === "latest" ? tr(" · 实验频道（latest）") : "",
        )}
      </div>

      {/* 不随包组件（libmmbd / KEYDB）：卡片上直接可见「不随包分发」+ compact 官方入口。 */}
      <NonBundledBlock
        componentId={component.id}
        links={vendorLinks}
        onOpenVendorLink={onOpenVendorLink}
      />

      <dl className="kv deps-card-kv">
        <div className="kv-row">
          <dt>{tr("安装路径")}</dt>
          <dd className="mono deps-path" title={component.installedPath ?? component.target}>
            {component.installedPath ?? tr("未安装")}
          </dd>
        </div>
        <div className="kv-row">
          <dt>{tr("许可")}</dt>
          <dd>{component.license}</dd>
        </div>
        {component.sourceUrls.length > 0 && (
          <div className="kv-row">
            <dt>{tr("对应源码")}</dt>
            <dd className="deps-path" title={component.sourceUrls.join("\n")}>
              {component.sourceUrls[0]}
            </dd>
          </div>
        )}
      </dl>

      <details style={{ marginTop: 4 }}>
        <summary className="muted">{tr("安装详情（来源与校验）")}</summary>
        <dl className="kv deps-card-kv">
          <div className="kv-row">
            <dt>{tr("组件标识")}</dt>
            <dd className="mono">{component.id}</dd>
          </div>
          <div className="kv-row">
            <dt>{tr("获取方式")}</dt>
            <dd>{ACQUISITION_LABELS[component.acquisition]}</dd>
          </div>
          <div className="kv-row">
            <dt>{tr("安装来源")}</dt>
            <dd>{COMPONENT_SOURCE_LABELS[component.source]}</dd>
          </div>
          {component.trustMode !== null && (
            <div className="kv-row">
              <dt>{tr("校验模式")}</dt>
              <dd>{TRUST_MODE_LABELS[component.trustMode]}</dd>
            </div>
          )}
          {component.sizeBytes !== null && (
            <div className="kv-row">
              <dt>{tr("固定资产")}</dt>
              <dd>{formatBytes(component.sizeBytes)}</dd>
            </div>
          )}
          {component.sha256 !== null && (
            <div className="kv-row">
              <dt>SHA256</dt>
              <dd
                className="mono deps-checksum"
                title={component.sha256}
                style={{ wordBreak: "break-all" }}
              >
                {component.sha256}
              </dd>
            </div>
          )}
          {component.downloadUrl !== null && (
            <div className="kv-row">
              <dt>{tr("实际下载源")}</dt>
              <dd
                className="deps-path"
                title={component.downloadUrl}
                style={{ wordBreak: "break-all" }}
              >
                {component.downloadUrl}
              </dd>
            </div>
          )}
          {component.previousVersion !== null && (
            <div className="kv-row">
              <dt>{tr("上一稳定版")}</dt>
              <dd>v{component.previousVersion}</dd>
            </div>
          )}
          {component.note !== "" && (
            <div className="kv-row">
              <dt>{tr("备注")}</dt>
              <dd>{component.note}</dd>
            </div>
          )}
        </dl>
      </details>

      {unverified && (
        <div className="hint-line">
          {tr("此组件由本地文件覆盖安装，")}<strong>{tr("未通过固定 SHA256 校验")}</strong>{tr("；请自行确认文件来源与版本。")}
        </div>
      )}

      {experimental && (
        <div className="hint-line">
          {tr("来自")} <strong>{tr("latest 实验频道")}</strong>{tr("，新版本可能破坏 BD-J 菜单或 CD 抓取。")}{" "}
          {rollbackHint}
        </div>
      )}

      {probe !== null && (
        <div className="deps-probe-summary">
          <span className={`probe-badge ${probe.state}`}>{PROBE_STATE_LABELS[probe.state]}</span>
          <span className="deps-probe-detail">{probe.detail}</span>
        </div>
      )}

      {/* R74/R106：KEYDB 专属卡片（更新/导入/恢复 + aacs/.MakeMKV 双写与同步开关）。 */}
      {isKeydb && keydb !== null && (
        <KeydbSection
          status={keydb.status}
          statusBusy={keydb.statusBusy}
          statusError={keydb.statusError}
          busy={busy}
          action={keydb.action}
          error={keydb.error}
          warning={keydb.warning}
          syncError={keydb.syncError}
          syncBusy={keydb.syncBusy}
          onRefresh={onRefresh}
          onUpdate={keydb.onUpdate}
          onImport={keydb.onImport}
          onRestore={keydb.onRestore}
          onToggleMakeMkvSync={keydb.onToggleMakeMkvSync}
          onDismissError={keydb.onDismissError}
          onDismissWarning={keydb.onDismissWarning}
          onDismissSyncError={keydb.onDismissSyncError}
        />
      )}

      {component.interrupted && (
        <div className="hint-line">{tr("上次安装被中断（应用退出/崩溃），可点「重试安装」继续。")}</div>
      )}
      {component.state === "installed" && component.healthy === false && (
        <div className="hint-line">
          {tr("{0}。请点「修复安装」。", requiresPin ? tr("安装文件缺失或工具未通过摘要与可执行性检查") : tr("安装记录存在但必需文件缺失（可能被杀毒软件隔离/手动删除）"))}
        </div>
      )}

      {component.error !== null && (
        <ErrorNote
          title={cancelledBefore ? tr("上次安装已取消") : tr("上次安装失败")}
          message={component.error}
          hint={describeDepsError(component.error)}
        />
      )}

      {!isKeydb && error !== null && (
        <ErrorNote
          title={
            cancelledNow
              ? tr("安装已取消")
              : active === "deploy"
                ? tr("部署失败")
                : tr("安装失败")
          }
          message={error}
          hint={describeDepsError(error)}
          onDismiss={onDismissError}
        />
      )}

      {/* R67：结构化错误诊断卡片（按 errorKind 给可操作建议，而不是让用户猜中文错误）。 */}
      {diagnosisTitle !== null && (
        <div className="deps-explain deps-diagnosis" role="note">
          <strong>{tr("诊断：{0}", diagnosisTitle)}</strong>
          {diagnosisHint !== null && <div>{diagnosisHint}</div>}
        </div>
      )}

      {/* R67：离线文件哈希不符后的受控覆盖（仅本地文件、单次、二次确认；不提供在线跳过）。 */}
      {!isKeydb && canInstall && !bundled && overrideCandidate !== null && (
        <div className="deps-explain deps-override" role="alert">
          <div>
            <strong>{tr("高级：仍要使用此本地文件？")}</strong>{tr("该文件未通过固定校验，存在安全 / 兼容风险。")}
          </div>
          <div className="mono deps-checksum" title={overrideCandidate}>
            {tr("实际 SHA-256 · {0}", overrideCandidate)}
          </div>
          <label className="deps-offline-label" htmlFor={overrideCheckId}>
            <input
              id={overrideCheckId}
              type="checkbox"
              checked={overrideChecked}
              disabled={busy}
              onChange={(event) => setApproved(event.target.checked ? candidate : undefined)}
            />{" "}
            {tr("我已了解风险：该文件未经校验，可能损坏、版本错误或被篡改")}
          </label>
          <div className="deps-offline-actions">
            <button
              type="button"
              className="btn small"
              disabled={busy || !overrideChecked || !offlineReady}
              onClick={() => onInstall(offlineZip.trim(), overrideCandidate)}
            >
              {tr("仍然安装（未校验）")}
            </button>
            <span className="card-meta">{tr("安装后会常驻「未校验」徽标；仅本次生效。")}</span>
          </div>
        </div>
      )}

      {!isKeydb && active !== null && (
        <div className="deps-progress-block" aria-live="polite">
          <div
            className={`deps-progress${percent === null ? " indeterminate" : ""}`}
            role="progressbar"
            aria-label={tr("{0}{1}进度", component.label, activeLabel)}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent ?? undefined}
            aria-valuetext={percent !== null ? `${percent}%` : tr("进行中")}
          >
            <div
              className="deps-progress-fill"
              style={percent !== null ? { width: `${percent}%` } : undefined}
            />
          </div>
          <div className="deps-progress-text">
            {cancelling
              ? tr("已请求取消，等待安装任务退出…")
              : active === "rollback"
                ? tr("正在回滚到 stable…")
                : progress !== null
                  ? PROGRESS_PHASE_LABELS[progress.phase]
                  : tr("正在执行…")}
          </div>
          {active !== "rollback" && <TaskDetails message={progress?.message} />}
        </div>
      )}

      {/* latest 实验频道安装（由更新检查区发起，本卡没有 `active` 操作）：显示进行中/取消请求提示。 */}
      {!isKeydb && active === null && cancellable && (
        <div className="deps-progress-block" aria-live="polite">
          <div className="deps-progress-text">
            {cancelling
              ? tr("已请求取消，等待安装任务退出…")
              : tr("安装进行中（latest）…")}
          </div>
        </div>
      )}

      {!isKeydb && !canInstall && (
        <>
          <div className="capability-note">
            {tr("组件安装与更新仅桌面端可用；版本、路径与状态仍可查看。")}
          </div>
          <div className="deps-actions">
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              onClick={onRefresh}
            >
              {tr("重新检测")}
            </button>
          </div>
        </>
      )}

      {!isKeydb && canInstall && (
        <div className="deps-actions">
        {bundled && (
          <button type="button" className="btn small primary" disabled={busy} onClick={onRefresh}>
            {tr("重新检测")}
          </button>
        )}
        {!bundled && component.installable && (
          <>
            <button
              type="button"
              className="btn small primary"
              disabled={busy}
              onClick={() => onInstall(null)}
            >
              {installBusy ? tr("安装中…") : installActionLabel(component)}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              aria-expanded={offlineOpen}
              onClick={() => setOfflineOpen((open) => !open)}
            >
              {offlineOpen ? tr("收起离线安装") : tr("离线安装…")}
            </button>
          </>
        )}
        {/*
          取消安装：busy 时**唯一可用**的按钮；只请求取消，最终状态等任务退出后刷新。
          不按 `bundled` 门禁——latest 实验安装由更新检查区发起，离线包内置组件同样可能是
          可取消的安装任务；是否可取消完全由 DepsPanel 的 cancellable/liveActiveId 决定。
        */}
        {cancellable && (
          <button
            type="button"
            className="btn small danger"
            disabled={cancelling}
            title={tr("取消本次安装并清理临时文件")}
            onClick={onCancelInstall}
          >
            {cancelling ? tr("取消中…") : tr("取消安装")}
          </button>
        )}
        {component.deployable && (
          <button
            type="button"
            className="btn small"
            disabled={busy || !deployAvailability.ready}
            title={
              deployAvailability.ready
                ? tr("把 MakeMKV 的 libmmbd64.dll 复制到 mpv 目录")
                : tr("暂不可部署：前置条件见下方说明")
            }
            onClick={onDeploy}
          >
            {deployBusy ? tr("部署中…") : tr("部署 libmmbd")}
          </button>
        )}
        {!bundled && component.rollbackAvailable && (
          <button
            type="button"
            className="btn small danger"
            disabled={busy}
            title={
              component.previousVersion !== null
                ? tr("恢复到 stable v{0}（不重新下载）", component.previousVersion)
                : tr("恢复到上一稳定版本（不重新下载）")
            }
            onClick={() => setRollbackConfirmOpen(true)}
          >
            {rollbackBusy ? tr("回滚中…") : tr("回滚到 stable")}
          </button>
        )}
        {!bundled && (
          <button type="button" className="btn small ghost" disabled={busy} onClick={onRefresh}>
            {tr("重新检测")}
          </button>
        )}
        </div>
      )}

      {!isKeydb && component.deployable && !deployAvailability.ready && (
        <div className="deps-explain">{deployAvailability.hint}</div>
      )}
      {!isKeydb && !bundled && unsupportedReason !== null && (
        <div className="deps-explain">{unsupportedReason}</div>
      )}

      {/* R68：回滚到 stable 的二次确认（默认不显示；确认后原子回滚，不重新下载）。 */}
      {!isKeydb && canInstall && !bundled && rollbackConfirmOpen && component.rollbackAvailable && (
        <div className="deps-confirm" role="alertdialog" aria-label={tr("确认回滚到 stable")}>
          <div className="deps-confirm-title">{tr("确认回滚到 stable 版本？")}</div>
          <p className="muted">
            {tr("将移走实验版{0}，恢复之前的稳定版{1}。无需下载，失败时保留现状。",
              component.installedVersion !== null ? ` v${component.installedVersion}` : "",
              component.previousVersion !== null ? ` v${component.previousVersion}` : "",
            )}
          </p>
          <div className="deps-confirm-actions">
            <button
              type="button"
              className="btn small danger"
              disabled={busy}
              onClick={() => {
                setRollbackConfirmOpen(false);
                onRollback();
              }}
            >
              {tr("确认回滚")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              onClick={() => setRollbackConfirmOpen(false)}
            >
              {tr("取消")}
            </button>
          </div>
        </div>
      )}

      {!isKeydb && canInstall && !bundled && offlineOpen && component.installable && (
        <div className="deps-offline">
          <label className="deps-offline-label" htmlFor={inputId}>
            {tr("离线安装包路径")}
          </label>
          <input
            id={inputId}
            className="deps-input"
            type="text"
            value={offlineZip}
            spellCheck={false}
            autoComplete="off"
            placeholder={tr("ZIP 压缩包的绝对路径")}
            onChange={(event) => changeOfflineZip(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !busy && offlineReady) {
                onInstall(offlineZip.trim());
              }
            }}
          />
          <div className="deps-offline-actions">
            <button
              type="button"
              className="btn small ghost"
              disabled={busy}
              title={tr("选择离线安装包")}
              onClick={() => void browseOfflineZip()}
            >
              {tr("浏览…")}
            </button>
            <button
              type="button"
              className="btn small"
              disabled={busy || !offlineReady}
              onClick={() => onInstall(offlineZip.trim())}
            >
              {tr("从本地安装包安装")}
            </button>
            <span className="card-meta">{tr("需与固定版本一致，仍校验 SHA256。")}</span>
          </div>
        </div>
      )}

      {extra}
    </li>
  );
}

type ProbeOnlyCardProps = DepsWizardCardProps & {
  card: Extract<WizardCard, { kind: "probe" }>;
};

function ProbeOnlyCard({
  card,
  busy,
  vendorLinks,
  onOpenVendorLink,
  onRefresh,
}: ProbeOnlyCardProps) {
  const { probe } = card;
  const note = PROBE_ONLY_SUMMARY[card.id] ?? tr("由系统或外部安装。");
  return (
    <li className="deps-card probe-only">
      <div className="deps-card-head">
        <span className="deps-card-name">{card.label}</span>
        <span className={`probe-badge ${probe.state}`}>{PROBE_STATE_LABELS[probe.state]}</span>
        <NonBundledBadge componentId={card.id} />
      </div>
      <div className="deps-card-id mono">
        {card.id}
        {probe.version !== null && ` · v${probe.version}`}
      </div>
      {/* 不随包组件（MakeMKV / WebView2）：卡片上直接可见「不随包分发」+ compact 官方入口。 */}
      <NonBundledBlock
        componentId={card.id}
        links={vendorLinks}
        onOpenVendorLink={onOpenVendorLink}
      />
      {probe.detail !== "" && <p className="deps-note">{probe.detail}</p>}
      {probe.path !== null && (
        <div className="deps-path mono" title={probe.path}>
          {probe.path}
        </div>
      )}
      <p className="deps-explain">{note}</p>
      <div className="deps-actions">
        <button type="button" className="btn small ghost" disabled={busy} onClick={onRefresh}>
          {tr("重新检测")}
        </button>
      </div>
    </li>
  );
}
