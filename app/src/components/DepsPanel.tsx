import { tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { PROBE_STATE_LABELS, formatTime } from "../lib/format";
import { MkvToolSetup, useMkvTools, refreshToolStatus } from "./MkvToolSetup";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  chapterErrorCode,
  describeChapterOcrError,
  describePaddleBytes,
  paddleOcrSourceLabel,
  summarizePaddleOcrStatus,
} from "../lib/chapterOcr";
import {
  buildWizardCards,
  cardId,
  countBundledComponents,
  describeDepsError,
  installDiagnostic,
  isCancelledInstallError,
  isRunningPhase,
  keydbViaLabel,
  libmmbdDeployAvailability,
  summarizeWizard,
  wizardPercent,
} from "../lib/deps";
import { useDepsProgress } from "../hooks/useDepsProgress";
import { useVendorLinkOpen, useVendorLinks } from "../hooks/useVendorLinks";
import {
  autoUpdate,
  chapterOcrCancelInstall,
  chapterOcrEngineStatus,
  chapterOcrInstallModels,
  depsCancelInstall,
  depsDeployLibmmbd,
  depsInstall,
  depsKeydbRestore,
  depsKeydbStatus,
  depsKeydbUpdate,
  depsRollback,
  depsStatus,
  resolveJreHome,
  resolveMpvPath,
  toErrorMessage,
} from "../lib/ipc";
import { summarizeProbe } from "../lib/probe";
import type { ProbeRow } from "../lib/probe";
import type {
  DepsStatusDto,
  KeydbStatusDto,
  KeydbUpdateResultDto,
  PaddleOcrStatusDto,
} from "../lib/types";
import type { InstallDiagnostic, WizardCard } from "../lib/deps";
import { AutoUpdateSection } from "./AutoUpdateSection";
import { DepsUpdatesSection } from "./DepsUpdatesSection";
import { DepsWizardCard } from "./DepsWizardCard";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";
import type { KeydbAction } from "./KeydbSection";

export interface DepsPanelProps {
  probe: ProbeRow[] | null;
  probeAt: Date | null;
  probeStale: boolean;
  busy: boolean;
  /** 触发 probe_environment（App 统一持有探测状态，顶栏胶囊复用）。 */
  onRefresh: () => void;
}

interface ResolveState {
  status: "loading" | "ready" | "error";
  mpv: string | null;
  jre: string | null;
  error: string | null;
}

const INITIAL_RESOLVE: ResolveState = { status: "loading", mpv: null, jre: null, error: null };

/** 与 App/其它卡片一致：仅在 Tauri 运行时执行只读命令。 */
const IS_TAURI_RUNTIME =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** 当前进行中的安装/部署操作（同一时间最多一个，后端也会互斥）。 */
interface DepsOperation {
  componentId: string;
  kind: "install" | "deploy" | "rollback";
}

interface CardError extends InstallDiagnostic {
  componentId: string;
  message: string;
}

/** 依赖卡片外框的统一折叠高度由 App.css 的 `.deps-card-clamp` 控制（默认 380px）。 */

interface DepsCardFrameProps {
  card: WizardCard;
  expanded: boolean;
  onToggle: (componentId: string) => void;
  children: ReactNode;
}

/**
 * 依赖卡片外框（等高 + 内部折叠）。
 *
 * `DepsWizardCard` 返回自己的 `<li>`（含边框/内边距），本外框负责：
 * - 用统一的 `max-height` 裁切过长内容（KEYDB 不再把同一行的其它卡片拉高，所有卡片等高）；
 * - 内容超出时显示底部渐隐 + 「展开全部内容」按钮，展开后完整显示（含卡片底部按钮/离线 zip/进度）；
 * - 折叠时对被裁掉的内容设 `inert`：Tab 不会聚焦到看不见的按钮；
 * - `ResizeObserver` 监听内容与可视高度变化，兼容 KEYDB 自动更新 details、安装进度等动态内容。
 */
function DepsCardFrame({ card, expanded, onToggle, children }: DepsCardFrameProps) {
  const componentId = cardId(card);
  const clampRef = useRef<HTMLDivElement | null>(null);
  const [overflowing, setOverflowing] = useState(false);
  // 展开后内容必然完整可见；是否显示「收起」由 expanded 决定（保留此前测得的 overflowing）。
  const showToggle = overflowing || expanded;

  useLayoutEffect(() => {
    const clamp = clampRef.current;
    if (clamp === null || expanded) return;
    const measure = () => {
      // 折叠态：scrollHeight 仍是完整内容高度，clientHeight 是被裁切后的可视高度。
      setOverflowing(clamp.scrollHeight > clamp.clientHeight + 2);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(clamp);
    const content = clamp.firstElementChild;
    if (content !== null) observer.observe(content);
    return () => observer.disconnect();
  }, [expanded]);

  useEffect(() => {
    const clamp = clampRef.current;
    if (clamp === null) return;
    // 被裁掉的内容不参与键盘 Tab 顺序；展开后恢复。
    clamp.inert = !expanded && overflowing;
  }, [expanded, overflowing]);

  return (
    <div
      className={card.kind === "probe" ? "deps-card-frame is-probe-only" : "deps-card-frame"}
      role="listitem"
      data-expanded={expanded ? "true" : "false"}
      data-overflowing={overflowing ? "true" : "false"}
    >
      <div className="deps-card-clamp" ref={clampRef}>
        {children}
      </div>
      {showToggle && (
        <div className="deps-card-foot">
          <button
            type="button"
            className="deps-card-expand"
            aria-expanded={expanded}
            onClick={() => onToggle(componentId)}
          >
            {expanded ? tr("收起内容 ▴") : tr("展开全部内容 ▾")}
          </button>
        </div>
      )}
    </div>
  );
}

/**
 * 依赖页（R37 升级为向导）：
 * - 向导卡片：manifest 固定组件（mpv / Temurin JRE 8 / libbluray-j2se / libmmbd /
 *   KEYDB / cyanrip / flac）+ 只探测组件（MakeMKV / WebView2）；显示状态/版本/路径/错误/
 *   许可与分发说明；
 * - 动作：在线安装/修复、离线 zip 导入（路径输入框，无 dialog 插件）、libmmbd 部署、重新探测环境；
 * - 非随包组件（libmmbd / KEYDB / MakeMKV / WebView2）卡片直接展示「不随包分发」标识与
 *   compact 官方获取入口（URL 来自 `vendor_links`，只打开浏览器/复制链接）；
 * - 进度：监听 `deps://progress`（卸载时 unlisten），安装结束自动刷新 `deps_status` +
 *   `probe_environment`；
 * - 原有只读探测/路径解析区块保留在向导下方（诊断细节）。
 */
export function DepsPanel({ probe, probeAt, probeStale, busy, onRefresh }: DepsPanelProps) {
  const toast = useToast();
  const { features } = useHostCapabilities();
  const canMutate = features.depsInstall;
  const [resolveState, setResolveState] = useState<ResolveState>(INITIAL_RESOLVE);
  const [resolveBusy, setResolveBusy] = useState(false);
  const autoProbeRequestedRef = useRef(false);
  const mountedRef = useRef(true);
  /** 路径解析代次：只有最新一次请求的结果才允许写回（防 StrictMode 并发/重入）。 */
  const resolveSeqRef = useRef(0);
  const resolveBusyRef = useRef(false);

  // ─── 章节命名扩展（可选）：只读状态 + 用户显式下载 ─────────────────────
  const { toolStatus: chapterTool, toolStatusBusy: chapterToolBusy, toolStatusError: chapterToolError, installations } = useMkvTools();
  const [paddleStatus, setPaddleStatus] = useState<PaddleOcrStatusDto | null>(null);
  const [paddleStatusBusy, setPaddleStatusBusy] = useState(false);
  const [paddleStatusError, setPaddleStatusError] = useState<string | null>(null);
  const [paddleError, setPaddleError] = useState<string | null>(null);
  const [paddleNotice, setPaddleNotice] = useState<string | null>(null);
  const [paddleInstallBusy, setPaddleInstallBusy] = useState(false);
  const [paddleCancelBusy, setPaddleCancelBusy] = useState(false);
  const paddleStatusBusyRef = useRef(false);
  const paddleInstallRef = useRef(false);

  // ─── 安装状态（deps_status）────────────────────────────────────────────
  const [status, setStatus] = useState<DepsStatusDto | null>(null);
  const [statusAt, setStatusAt] = useState<Date | null>(null);
  const [statusBusy, setStatusBusy] = useState(false);
  const [statusError, setStatusError] = useState<string | null>(null);
  const statusBusyRef = useRef(false);
  const statusSeqRef = useRef(0);

  // ─── 安装/部署操作 + 进度事件 ──────────────────────────────────────────
  const [operation, setOperation] = useState<DepsOperation | null>(null);
  const [cardError, setCardError] = useState<CardError | null>(null);
  const operationRef = useRef<DepsOperation | null>(null);
  /**
   * 已请求取消、正在等待安装任务在检查点退出的组件 id。
   * **只代表「取消中」**，不伪造「已取消」：最终状态由 `deps_install` reject
   * `[INSTALL_CANCELLED]` / `deps_status` 刷新决定。
   */
  const [cancellingId, setCancellingId] = useState<string | null>(null);
  const cancellingRef = useRef<string | null>(null);
  /** R68：更新检查/latest 安装/切频道等区域操作（与安装互斥；后端另有唯一安装槽位）。 */
  const [updatesBusy, setUpdatesBusy] = useState(false);
  const { progress, listenError, clear: clearProgress } = useDepsProgress();

  // ─── R74/R106：KEYDB 一键更新（状态/动作与通用安装互斥）──────────────────
  const [keydbStatus, setKeydbStatus] = useState<KeydbStatusDto | null>(null);
  const [keydbStatusBusy, setKeydbStatusBusy] = useState(false);
  const [keydbStatusError, setKeydbStatusError] = useState<string | null>(null);
  const [keydbAction, setKeydbAction] = useState<KeydbAction | null>(null);
  const [keydbError, setKeydbError] = useState<string | null>(null);
  /** R106：aacs 成功但 `.MakeMKV` 同步失败的 warning（partial；可复制）。 */
  const [keydbWarning, setKeydbWarning] = useState<string | null>(null);
  /** R106：「同步到 .MakeMKV」开关保存中/失败。 */
  const [keydbSyncBusy, setKeydbSyncBusy] = useState(false);
  const [keydbSyncError, setKeydbSyncError] = useState<string | null>(null);
  const keydbStatusBusyRef = useRef(false);
  const keydbStatusSeqRef = useRef(0);
  const keydbActionRef = useRef<KeydbAction | null>(null);
  const keydbSyncBusyRef = useRef(false);

  // ─── R75：外部工具官方获取入口（deps-lock links/vendorLinks；只读内存）────
  const vendorLinksQuery = useVendorLinks();
  const openVendorLinkForUi = useVendorLinkOpen();

  // ─── R111：依赖卡片等高折叠（KEYDB 长内容默认折叠；操作/错误自动展开对应卡片）──
  const [expandedCards, setExpandedCards] = useState<ReadonlySet<string>>(() => new Set());
  const toggleCardExpanded = useCallback((componentId: string) => {
    setExpandedCards((prev) => {
      const next = new Set(prev);
      if (next.has(componentId)) next.delete(componentId);
      else next.add(componentId);
      return next;
    });
  }, []);
  const expandCard = useCallback((componentId: string) => {
    setExpandedCards((prev) => (prev.has(componentId) ? prev : new Set(prev).add(componentId)));
  }, []);

  // 安装/部署/回滚、KEYDB 操作或错误提示出现时自动展开对应卡片，避免关键按钮/进度被折叠裁掉。
  useEffect(() => {
    if (operation !== null) expandCard(operation.componentId);
  }, [operation, expandCard]);
  useEffect(() => {
    if (cardError !== null) expandCard(cardError.componentId);
  }, [cardError, expandCard]);
  useEffect(() => {
    if (
      keydbAction !== null ||
      keydbError !== null ||
      keydbWarning !== null ||
      keydbSyncError !== null
    ) {
      expandCard("keydb");
    }
  }, [keydbAction, keydbError, keydbWarning, keydbSyncError, expandCard]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (autoProbeRequestedRef.current) return;
    autoProbeRequestedRef.current = true;
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
    if (probe === null && !busy) onRefresh();
  }, [probe, busy, onRefresh]);

  const loadResolve = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setResolveState({ status: "ready", mpv: null, jre: null, error: null });
      return;
    }
    if (resolveBusyRef.current) return;
    resolveBusyRef.current = true;
    const seq = ++resolveSeqRef.current;
    setResolveBusy(true);
    setResolveState((current) => ({ ...current, status: "loading", error: null }));
    try {
      const [mpv, jre] = await Promise.all([resolveMpvPath(), resolveJreHome()]);
      if (!mountedRef.current || resolveSeqRef.current !== seq) return;
      setResolveState({ status: "ready", mpv, jre, error: null });
    } catch (error) {
      if (!mountedRef.current || resolveSeqRef.current !== seq) return;
      setResolveState((current) => ({
        ...current,
        status: "error",
        error: toErrorMessage(error),
      }));
    } finally {
      resolveBusyRef.current = false;
      if (mountedRef.current && resolveSeqRef.current === seq) setResolveBusy(false);
    }
  }, []);

  useEffect(() => {
    void loadResolve();
  }, [loadResolve]);

  /** 读取 manifest 安装状态（只读；不联网）。 */
  const loadStatus = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
    if (statusBusyRef.current) return;
    statusBusyRef.current = true;
    const seq = ++statusSeqRef.current;
    setStatusBusy(true);
    try {
      const next = await depsStatus();
      if (!mountedRef.current || statusSeqRef.current !== seq) return;
      setStatus(next);
      setStatusAt(new Date());
      setStatusError(null);
    } catch (error) {
      if (!mountedRef.current || statusSeqRef.current !== seq) return;
      setStatusError(toErrorMessage(error));
    } finally {
      statusBusyRef.current = false;
      if (mountedRef.current && statusSeqRef.current === seq) setStatusBusy(false);
    }
  }, []);

  useEffect(() => {
    void loadStatus();
  }, [loadStatus, installations]);

  /** R74：读取 KEYDB 当前状态（只读、不联网；命中文件会算 SHA256/行数）。 */
  const loadKeydbStatus = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
    if (keydbStatusBusyRef.current) return;
    keydbStatusBusyRef.current = true;
    const seq = ++keydbStatusSeqRef.current;
    setKeydbStatusBusy(true);
    try {
      const next = await depsKeydbStatus();
      if (!mountedRef.current || keydbStatusSeqRef.current !== seq) return;
      setKeydbStatus(next);
      setKeydbStatusError(null);
    } catch (error) {
      if (!mountedRef.current || keydbStatusSeqRef.current !== seq) return;
      setKeydbStatusError(toErrorMessage(error));
    } finally {
      keydbStatusBusyRef.current = false;
      if (mountedRef.current && keydbStatusSeqRef.current === seq) setKeydbStatusBusy(false);
    }
  }, []);

  useEffect(() => {
    void loadKeydbStatus();
  }, [loadKeydbStatus]);

  /** 只读查询 PaddleOCR 模型状态（不联网；不会自动下载）。 */
  const loadPaddleStatus = useCallback(async () => {
    if (!IS_TAURI_RUNTIME || paddleStatusBusyRef.current) return;
    paddleStatusBusyRef.current = true;
    setPaddleStatusBusy(true);
    setPaddleStatusError(null);
    try {
      const next = await chapterOcrEngineStatus();
      if (mountedRef.current) setPaddleStatus(next);
    } catch (error) {
      if (mountedRef.current) setPaddleStatusError(toErrorMessage(error));
    } finally {
      paddleStatusBusyRef.current = false;
      if (mountedRef.current) setPaddleStatusBusy(false);
    }
  }, []);

  useEffect(() => {
    void loadPaddleStatus();
  }, [loadPaddleStatus]);

  /** 用户显式点击「下载增强模型」：唯一会联网的路径（约 30 MiB）。 */
  const installPaddleModels = useCallback(async () => {
    if (!IS_TAURI_RUNTIME || paddleInstallRef.current) return;
    paddleInstallRef.current = true;
    setPaddleInstallBusy(true);
    setPaddleCancelBusy(false);
    setPaddleError(null);
    setPaddleNotice(null);
    try {
      const result = await chapterOcrInstallModels();
      if (!mountedRef.current) return;
      const message = result.message.trim() !== "" ? result.message : tr("增强 OCR 模型已安装。");
      setPaddleNotice(message);
      toast.push({ source: "task", kind: "success", title: tr("增强 OCR 模型"), message });
      await loadPaddleStatus();
    } catch (error) {
      if (!mountedRef.current) return;
      const raw = toErrorMessage(error);
      if (chapterErrorCode(raw) === "OCR_PADDLE_INSTALL_CANCELLED") {
        const hint = describeChapterOcrError(raw) ?? tr("已取消增强 OCR 模型下载。");
        setPaddleNotice(hint);
        toast.push({
          source: "task",
          kind: "warn",
          title: tr("已取消增强 OCR 模型下载"),
          message: tr("临时文件已清理；已安装模型未受影响。"),
        });
      } else {
        setPaddleError(raw);
        toast.pushError(
          tr("增强 OCR 模型下载失败"),
          error,
          describeChapterOcrError(raw) ?? undefined,
          "task",
        );
      }
      await loadPaddleStatus();
    } finally {
      paddleInstallRef.current = false;
      if (mountedRef.current) {
        setPaddleInstallBusy(false);
        setPaddleCancelBusy(false);
      }
    }
  }, [loadPaddleStatus, toast]);

  /** 取消正在进行的模型下载（后端在下一个分块检查点退出并清理临时文件）。 */
  const cancelPaddleInstall = useCallback(async () => {
    if (!paddleInstallRef.current || paddleCancelBusy) return;
    setPaddleCancelBusy(true);
    try {
      const sent = await chapterOcrCancelInstall();
      if (!mountedRef.current) return;
      setPaddleNotice(
        sent
          ? tr("已请求取消下载，将清理临时文件，已有模型不受影响。")
          : tr("当前没有正在进行的模型下载。"),
      );
    } catch (error) {
      if (mountedRef.current) setPaddleError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setPaddleCancelBusy(false);
    }
  }, [paddleCancelBusy]);

  /** 重新探测环境：安装状态 + 路径解析 + KEYDB 状态 + 章节命名扩展 + 只读环境探测。 */
  const refreshAll = useCallback(() => {
    void loadStatus();
    // 安装/部署 mpv、Temurin JRE 8 后若无条件刷新「路径解析」，页面下方会一直停留在「未找到」
    //（审查 Minor）。refreshAll 同时服务顶部「重新探测环境」与卡片内的重新探测按钮。
    void loadResolve();
    void loadKeydbStatus();
    void refreshToolStatus();
    void loadPaddleStatus();
    onRefresh();
  }, [
    loadKeydbStatus,
    loadPaddleStatus,
    loadResolve,
    loadStatus,
    onRefresh,
  ]);

  /** 收尾：清进度、刷新状态与探测、错误落到卡片。 */
  const finishOperation = useCallback(
    (finished: DepsOperation, error: unknown, successMessage: string | null, offlineZip?: string | null) => {
      const errorMessage = error !== null ? toErrorMessage(error) : null;
      if (successMessage !== null) {
        // toast 是应用级的：卸载后仍要让用户看到操作结果。
        toast.push({ source: "task", kind: "success", title: tr("依赖向导"), message: successMessage });
      } else if (errorMessage !== null && isCancelledInstallError(errorMessage)) {
        // 取消不是失败：中性提示「已取消」，不显示红色安装失败 toast。
        toast.push({
          source: "task",
          kind: "warn",
          title: tr("安装已取消"),
          message: tr("临时下载/解压文件已清理；已安装版本未受影响，可随时重新安装。"),
        });
      }
      // 卸载后不得再写组件局部状态（避免 React 警告/无意义更新），只保留应用级刷新。
      if (mountedRef.current) {
        if (error !== null) {
          setCardError({
            componentId: finished.componentId,
            message: errorMessage ?? "",
            ...installDiagnostic(error, finished.componentId, offlineZip),
          });
        } else {
          setCardError(null);
        }
        setOperation(null);
        setCancellingId(null);
        clearProgress(finished.componentId);
      }
      cancellingRef.current = null;
      operationRef.current = null;
      // 安装/部署会改变依赖可用性：刷新安装状态、路径解析与 probe_environment（均只读）。
      void loadStatus();
      void loadResolve();
      onRefresh();
    },
    [clearProgress, loadResolve, loadStatus, onRefresh, toast],
  );

  const runInstall = useCallback(
    async (componentId: string, offlineZip: string | null, overrideSha256: string | null = null) => {
      if (operationRef.current !== null) return;
      const next: DepsOperation = { componentId, kind: "install" };
      operationRef.current = next;
      setOperation(next);
      setCardError(null);
      try {
        // R67：overrideSha256 仅在「离线文件 + 二次确认」路径非空（后端会二次核对实际哈希；
        // 在线安装不提供跳过校验，传了也会被后端拒绝）。
        const result = await depsInstall(componentId, offlineZip, overrideSha256);
        finishOperation(next, null, result.message);
      } catch (error) {
        finishOperation(next, error, null, overrideSha256 ? null : offlineZip);
      }
    },
    [finishOperation],
  );

  /** 请求取消某组件的安装（真正的中断由后端安装器在检查点完成；这里只提示「已请求」）。 */
  const runCancelInstall = useCallback(
    async (componentId: string) => {
      if (cancellingRef.current !== null) return;
      cancellingRef.current = componentId;
      setCancellingId(componentId);
      try {
        const result = await depsCancelInstall(componentId);
        toast.push({
          source: "user",
          kind: "warn",
          title: result.alreadyRequested ? tr("取消请求已存在") : tr("已请求取消"),
          message: result.message,
        });
      } catch (error) {
        // 取消请求被拒绝（无任务/已结束/不支持/正在装其它组件）：如实提示，不假装已取消。
        cancellingRef.current = null;
        if (mountedRef.current) setCancellingId(null);
        toast.pushError(
          tr("取消安装失败"),
          error,
          describeDepsError(toErrorMessage(error)) ?? undefined,
          "user",
        );
      }
    },
    [toast],
  );

  /** `deps://progress` 里仍处于运行阶段的组件 id（latest 安装由更新区发起，本面板用事件识别）。 */
  const liveActiveId = useMemo(() => {
    for (const [componentId, event] of Object.entries(progress)) {
      if (isRunningPhase(event.phase)) return componentId;
    }
    return null;
  }, [progress]);

  /** 本面板当前可取消的组件：安装（含 latest）进行中才可取消；部署/回滚明确不可取消。 */
  const cancellableId =
    operation !== null
      ? operation.kind === "install"
        ? operation.componentId
        : null
      : updatesBusy
        ? liveActiveId
        : null;

  // 任务退出后清掉「取消中」状态，避免按钮永远停在取消中：
  // - 本面板发起的安装由 `finishOperation` 清理；
  // - latest 安装由更新区发起，以 `updatesBusy`（onBusyChange）结束为准（latest 失败不保证发终态事件）。
  useEffect(() => {
    if (cancellingId === null || operation !== null) return;
    if (updatesBusy) return;
    cancellingRef.current = null;
    setCancellingId(null);
    // latest 安装被取消后更新区只在成功路径刷新；这里补一次安装状态/探测刷新，
    // 让「取消 → 状态回到未安装/旧版本可用」对用户可见（只读命令，不改变语义）。
    void loadStatus();
    onRefresh();
  }, [cancellingId, operation, updatesBusy, loadStatus, onRefresh]);

  const runDeploy = useCallback(async () => {
    if (operationRef.current !== null) return;
    const next: DepsOperation = { componentId: "libmmbd", kind: "deploy" };
    operationRef.current = next;
    setOperation(next);
    setCardError(null);
    try {
      const result = await depsDeployLibmmbd();
      finishOperation(next, null, result.message);
    } catch (error) {
      finishOperation(next, error, null);
    }
  }, [finishOperation]);

  /** R68：回滚某组件的 latest 实验安装到 stable 版本（原子；不重新下载）。 */
  const runRollback = useCallback(
    async (componentId: string) => {
      if (operationRef.current !== null) return;
      const next: DepsOperation = { componentId, kind: "rollback" };
      operationRef.current = next;
      setOperation(next);
      setCardError(null);
      try {
        const result = await depsRollback(componentId);
        finishOperation(next, null, result.message);
      } catch (error) {
        finishOperation(next, error, null);
      }
    },
    [finishOperation],
  );

  /** R74/R106：执行一次 KEYDB 操作（更新/导入/恢复）并收尾刷新状态与探测。 */
  const runKeydbAction = useCallback(
    async (kind: KeydbAction, run: () => Promise<KeydbUpdateResultDto>) => {
      if (keydbActionRef.current !== null || operationRef.current !== null) return;
      keydbActionRef.current = kind;
      setKeydbAction(kind);
      setKeydbError(null);
      setKeydbWarning(null);
      try {
        const result = await run();
        // R106：partial（aacs 成功、.MakeMKV 失败）不算失败，但必须明确告知 + 可复制。
        if (result.partial) {
          const message = result.warnings.length > 0
            ? result.warnings.join("\n")
            : tr("aacs 目录已更新成功，但同步到 .MakeMKV 失败");
          if (mountedRef.current) setKeydbWarning(message);
          toast.push({
            source: "task",
            kind: "warn",
            title: "KEYDB（partial）",
            message: tr("{0}：aacs 已成功；.MakeMKV 同步失败，可重试", keydbViaLabel(result.via)),
          });
        } else {
          toast.push({
            source: "task",
            kind: "success",
            title: "KEYDB",
            message: `${keydbViaLabel(result.via)}：${result.message}`,
          });
        }
      } catch (error) {
        if (mountedRef.current) setKeydbError(toErrorMessage(error));
      } finally {
        keydbActionRef.current = null;
        if (mountedRef.current) setKeydbAction(null);
        void loadKeydbStatus();
        onRefresh();
      }
    },
    [loadKeydbStatus, onRefresh, toast],
  );

  const runKeydbUpdate = useCallback(
    () => void runKeydbAction("update", () => depsKeydbUpdate()),
    [runKeydbAction],
  );
  const runKeydbImport = useCallback(
    (zipPath: string) => void runKeydbAction("import", () => depsKeydbUpdate(zipPath)),
    [runKeydbAction],
  );
  const runKeydbRestore = useCallback(
    () => void runKeydbAction("restore", () => depsKeydbRestore()),
    [runKeydbAction],
  );
  const dismissKeydbError = useCallback(() => setKeydbError(null), []);
  const dismissKeydbWarning = useCallback(() => setKeydbWarning(null), []);
  const dismissKeydbSyncError = useCallback(() => setKeydbSyncError(null), []);

  /**
   * R106：切换「同步到 `.MakeMKV`」开关（`auto_update` configure 持久化）。
   *
   * 只影响后续更新/导入/自动更新；关闭不会删除既有 `.MakeMKV\KEYDB.cfg`。
   */
  const toggleKeydbMakeMkvSync = useCallback(
    async (enabled: boolean) => {
      if (keydbSyncBusyRef.current || keydbActionRef.current !== null || operationRef.current !== null) {
        return;
      }
      keydbSyncBusyRef.current = true;
      setKeydbSyncBusy(true);
      setKeydbSyncError(null);
      try {
        await autoUpdate({ action: "configure", keydbSyncMakeMkv: enabled });
        toast.push({
          source: "user",
          kind: "success",
          message: enabled
            ? tr("已开启 KEYDB 同步到 .MakeMKV（下次更新/导入/自动更新生效）")
            : tr("已关闭 KEYDB 同步到 .MakeMKV（只写 aacs 标准路径）"),
        });
      } catch (error) {
        if (mountedRef.current) {
          const message = toErrorMessage(error);
          setKeydbSyncError(message);
          toast.push({ source: "user", kind: "error", message });
        }
      } finally {
        keydbSyncBusyRef.current = false;
        if (mountedRef.current) setKeydbSyncBusy(false);
        void loadKeydbStatus();
      }
    },
    [loadKeydbStatus, toast],
  );

  /** KEYDB 卡片专属 props（仅 keydb 卡片传入；其它卡片为 null）。 */
  const keydbCard = useMemo(
    () => ({
      status: keydbStatus,
      statusBusy: keydbStatusBusy,
      statusError: keydbStatusError,
      action: keydbAction,
      error: keydbError,
      warning: keydbWarning,
      syncError: keydbSyncError,
      syncBusy: keydbSyncBusy,
      onUpdate: runKeydbUpdate,
      onImport: runKeydbImport,
      onRestore: runKeydbRestore,
      onToggleMakeMkvSync: (enabled: boolean) => void toggleKeydbMakeMkvSync(enabled),
      onDismissError: dismissKeydbError,
      onDismissWarning: dismissKeydbWarning,
      onDismissSyncError: dismissKeydbSyncError,
    }),
    [
      dismissKeydbError,
      dismissKeydbSyncError,
      dismissKeydbWarning,
      keydbAction,
      keydbError,
      keydbStatus,
      keydbStatusBusy,
      keydbStatusError,
      keydbSyncBusy,
      keydbSyncError,
      keydbWarning,
      runKeydbImport,
      runKeydbRestore,
      runKeydbUpdate,
      toggleKeydbMakeMkvSync,
    ],
  );

  // MKVToolNix 同时支持复用系统工具。在可选扩展中只显示实际生效的那一项。
  const cards = useMemo(() => buildWizardCards(status, probe).filter((card) => cardId(card) !== "mkvtoolnix"), [uiLanguage(), status, probe]);
  const mkvPackage = status?.components.find((item) => item.id === "mkvtoolnix") ?? null;
  const summary = useMemo(() => summarizeWizard(cards), [uiLanguage(), cards]);
  const deployAvailability = useMemo(() => libmmbdDeployAvailability(cards), [uiLanguage(), cards]);
  const readyPercent = wizardPercent(summary);
  const probeSummary = summarizeProbe(probe);
  const bundledCount = useMemo(() => countBundledComponents(status), [status]);
  const statusText = statusBusy
    ? tr("正在刷新状态…")
    : statusAt !== null
      ? tr("安装状态更新于 {0}", formatTime(statusAt))
      : tr("尚未读取安装状态");
  const probeStatusText = busy
    ? tr("正在探测本机依赖…")
    : probeAt !== null
      ? tr("上次探测 {0}{1}", formatTime(probeAt), probeStale ? tr("（结果可能已过期）") : "")
      : tr("尚未探测");
  // 顶部只保留就绪度一句话；离线组件数/上次探测/安装状态时刻收进 title，
  // 避免同一行堆叠三段状态串（具体路径与探测明细仍在下方「运行路径解析…」折叠区）。
  const wizardStatusText =
    status === null ? tr("向导状态读取中…") : tr("向导 {0}/{1} 就绪", summary.ready, summary.total);
  const wizardStatusTitle = [
    probeStatusText,
    statusText,
    bundledCount > 0 ? tr("离线安装包提供 {0} 项组件", bundledCount) : null,
  ]
    .filter((part): part is string => part !== null)
    .join(" · ");
  const paddleReady = paddleStatus?.available === true;
  const paddleSummary = useMemo(() => summarizePaddleOcrStatus(paddleStatus), [uiLanguage(), paddleStatus]);

  return (
    <div className="bs-fit-page" aria-label={tr("运行环境与组件中心")}>
      {/* 固定顶部：就绪度进度条与一键探测 */}
      <section className="bs-command-deck" aria-label={tr("运行环境总览")}>
        <div className="bs-command-row">
          <div className="wizard-summary" style={{ flex: 1, margin: 0 }}>
            <div
              className="wizard-track"
              role="progressbar"
              aria-label={tr("必需依赖就绪度")}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={readyPercent}
              style={{ maxWidth: 260 }}
            >
              <div className="wizard-fill" style={{ width: `${readyPercent}%` }} />
            </div>
            <span className="wizard-text" aria-live="polite" title={wizardStatusTitle}>
              {wizardStatusText}
            </span>
          </div>

          <div className="bs-command-actions">
            <button
              type="button"
              className="btn primary"
              onClick={refreshAll}
              disabled={busy}
              title={tr("重新探测本机依赖环境")}
            >
              {busy ? tr("探测中…") : tr("重新探测")}
            </button>
          </div>
        </div>

        {statusError !== null && (
          <ErrorNote
            title={tr("读取依赖安装状态失败")}
            message={statusError}
            hint={describeDepsError(statusError)}
            onDismiss={() => setStatusError(null)}
          />
        )}
        {listenError !== null && (
          <div className="hint-line">
            {tr("无法接收进度 · {0}", listenError)}
          </div>
        )}
        {!canMutate && (
          <div className="capability-note">
            {tr("组件安装与更新仅桌面端可用；版本、路径与状态仍可查看。")}
          </div>
        )}
      </section>

      {/* 单屏滚动主区：全部组件卡片（含 KEYDB）同屏归并展示，无子选项卡嵌套 */}
      <div className="bs-fit-pane bs-pane-scroll">
        {/* R75：非随包组件卡片上的官方入口（URL 只来自 deps-lock 的 vendor_links 快照）。 */}
        {vendorLinksQuery.error !== null && (
          <ErrorNote
            title={tr("读取官方获取入口失败")}
            message={vendorLinksQuery.error}
            hint={tr("卡片上的「官网/下载」入口可能暂时缺失。")}
            onDismiss={vendorLinksQuery.refresh}
          />
        )}
        {status === null && statusBusy && (
          <div className="loading-line">{tr("正在读取依赖安装状态…")}</div>
        )}

        {cards.length === 0 && status !== null ? (
          <div className="empty-state">{tr("暂无可展示的运行组件。")}</div>
        ) : (
          <div className="deps-card-grid" role="list" aria-label={tr("依赖组件")}>
            {cards.map((card) => {
              const id = cardId(card);
              return (
                <DepsCardFrame
                  key={card.key}
                  card={card}
                  expanded={expandedCards.has(id)}
                  onToggle={toggleCardExpanded}
                >
                  <DepsWizardCard
                    card={card}
                    progress={progress[id] ?? null}
                    busy={operation !== null || updatesBusy || keydbAction !== null}
                    active={
                      operation !== null && operation.componentId === id ? operation.kind : null
                    }
                    cancellable={cancellableId === id}
                    cancelling={cancellingId === id}
                    onCancelInstall={() => void runCancelInstall(id)}
                    failure={cardError?.componentId === id ? cardError : null}
                    deployAvailability={deployAvailability}
                    keydb={id === "keydb" ? keydbCard : null}
                    vendorLinks={vendorLinksQuery.links}
                    onOpenVendorLink={openVendorLinkForUi}
                    extra={
                      id === "keydb" && canMutate ? (
                        <details className="cd-diagnostics keydb-auto-update">
                          <summary>{tr("KEYDB 自动更新计划（默认每 7 天检查；失败保留旧库）")}</summary>
                          <div style={{ marginTop: 10 }}>
                            <AutoUpdateSection
                              component="keydb"
                              busy={busy || keydbAction !== null}
                              onKeydbChanged={() => void loadKeydbStatus()}
                            />
                          </div>
                        </details>
                      ) : null
                    }
                    onInstall={(offlineZip, overrideSha256) =>
                      void runInstall(id, offlineZip, overrideSha256 ?? null)
                    }
                    onDeploy={() => void runDeploy()}
                    onRollback={() => void runRollback(id)}
                    onRefresh={refreshAll}
                    onDismissError={() => setCardError(null)}
                  />
                </DepsCardFrame>
              );
            })}
          </div>
        )}

        {/* 组件更新检查区（KEYDB 自动更新已并入上方同一张 KEYDB 卡片，避免双卡重复） */}
        {canMutate && (
          <DepsUpdatesSection
            status={status}
            busy={busy || operation !== null}
            onBusyChange={setUpdatesBusy}
            onRefresh={refreshAll}
          />
        )}

        <section className="card deps-ext-card" aria-label={tr("可选扩展")}>
          <div className="card-head">
            <h2 className="card-title">{tr("可选扩展")}</h2>
          </div>
          <div className="deps-ext-grid">
            <div className="deps-ext-item">
              <div className="deps-ext-head">
                <h3 className="deps-ext-title">
                  MKVToolNix (<code className="mono">mkvpropedit</code> /{" "}
                  <code className="mono">mkvmerge</code>)
                </h3>
                <div className="deps-ext-meta">
                  {chapterTool === null ? (
                    <span className="badge neutral">
                      {chapterToolBusy ? tr("检测中…") : tr("未检测")}
                    </span>
                  ) : (
                    <>
                      <span className={`badge ${chapterTool.available ? "ok" : "warn"}`}>
                        <code className="mono">mkvpropedit</code> · {chapterTool.available ? tr("已就绪") : tr("缺失")}
                      </span>
                      <span
                        className={`badge ${
                          chapterTool.mkvmergeAvailable === true ? "ok" : "warn"
                        }`}
                      >
                        <code className="mono">mkvmerge</code> · {chapterTool.mkvmergeAvailable === true ? tr("已就绪") : tr("缺失")}
                      </span>
                    </>
                  )}
                  {chapterToolBusy && chapterTool !== null && (
                    <span className="badge neutral">{tr("检测中…")}</span>
                  )}
                </div>
              </div>
              <p className="deps-ext-desc">
                {tr("用于「章节命名」写回 MKV，或按 MPLS 无损拆分动画 BD 合集。")}
              </p>
              {chapterTool !== null &&
                (chapterTool.available || chapterTool.mkvmergeAvailable === true) && (
                  <div className="deps-ext-meta">
                    {chapterTool.available && (
                      <>
                        <span className="badge neutral">
                          mkvpropedit
                          {(chapterTool.toolSourceLabel ?? chapterTool.toolSource ?? "") !== ""
                            ? ` · ${chapterTool.toolSourceLabel ?? chapterTool.toolSource}`
                            : ""}
                        </span>
                        <span
                          className="mono deps-ext-path"
                          title={chapterTool.toolPath ?? undefined}
                        >
                          {chapterTool.toolPath ?? tr("路径未知")}
                        </span>
                      </>
                    )}
                    {chapterTool.mkvmergeAvailable === true && (
                      <>
                        <span className="badge neutral">
                          mkvmerge
                          {(
                            chapterTool.mkvmergeSourceLabel ??
                            chapterTool.mkvmergeSource ??
                            ""
                          ) !== ""
                            ? ` · ${chapterTool.mkvmergeSourceLabel ?? chapterTool.mkvmergeSource}`
                            : ""}
                        </span>
                        <span
                          className="mono deps-ext-path"
                          title={chapterTool.mkvmergePath ?? undefined}
                        >
                          {chapterTool.mkvmergePath ?? tr("路径未知")}
                        </span>
                      </>
                    )}
                  </div>
                )}
              {chapterTool?.configuredDirectory && (
                <p className="deps-ext-desc">{tr("指定目录")} <span className="mono">{chapterTool.configuredDirectory}</span>
                  {![chapterTool.toolSource, chapterTool.mkvmergeSource].includes("configured_directory") &&
                    <span> {tr("· 当前未使用此目录，实际来源见上方")}</span>}
                </p>
              )}
              <MkvToolSetup component={mkvPackage} disabled={!!operation || updatesBusy || keydbAction !== null} />
              {chapterToolError && <span className="hint-line" role="alert">{chapterToolError}</span>}
            </div>

            <div className="deps-ext-item">
              <div className="deps-ext-head">
                <h3 className="deps-ext-title">{tr("增强菜单 OCR（PaddleOCR PP-OCRv6）")}</h3>
                <span className={`badge ${paddleReady ? "ok" : "neutral"}`}>
                  {paddleStatusBusy
                    ? tr("检测中…")
                    : paddleReady
                      ? tr("已安装")
                      : tr("可选未装")}
                </span>
              </div>
              <p className="deps-ext-desc">
                {tr("安装 PP-OCRv6 模型（约 30 MiB），提升双列 / 复杂背景蓝光菜单的识别率。")}
              </p>
              {paddleReady && paddleStatus !== null && (
                <div className="deps-ext-meta">
                  <span className="badge neutral">
                    {paddleOcrSourceLabel(paddleStatus.source)}
                  </span>
                  <span
                    className="mono deps-ext-path"
                    title={paddleStatus.modelDir ?? undefined}
                  >
                    {tr("{0} · 已安装 {1}", paddleStatus.version, describePaddleBytes(paddleStatus.installedBytes))}
                  </span>
                </div>
              )}
              <div className="deps-ext-actions">
                {canMutate ? (
                  <>
                    {paddleStatus === null || paddleSummary.canInstall || paddleReady ? (
                      <button
                        type="button"
                        className={`btn small ${paddleReady ? "ghost" : "primary"}`}
                        onClick={() => void installPaddleModels()}
                        disabled={paddleInstallBusy || !IS_TAURI_RUNTIME}
                        title={tr("下载 PaddleOCR PP-OCRv6 模型（约 {0}）", describePaddleBytes(
                          paddleStatus?.expectedDownloadBytes ?? 31_191_354,
                        ))}
                      >
                        {paddleInstallBusy
                          ? tr("下载中…")
                          : paddleReady
                            ? tr("重新下载增强模型")
                            : tr("下载增强模型")}
                      </button>
                    ) : (
                      <span className="muted">
                        {tr("已使用自定义模型目录，在线下载不可用。")}
                      </span>
                    )}
                    {paddleInstallBusy && (
                      <button
                        type="button"
                        className="btn small ghost"
                        onClick={() => void cancelPaddleInstall()}
                        disabled={paddleCancelBusy}
                        title={tr("取消下载并清理临时文件")}
                      >
                        {paddleCancelBusy ? tr("取消中…") : tr("取消下载")}
                      </button>
                    )}
                  </>
                ) : (
                  <span className="capability-note">{tr("增强 OCR 模型安装仅桌面端可用。")}</span>
                )}
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => void loadPaddleStatus()}
                  disabled={paddleStatusBusy || paddleInstallBusy}
                  title={tr("刷新模型状态")}
                >
                  {paddleStatusBusy ? tr("查询中…") : tr("刷新状态")}
                </button>
              </div>
              {paddleNotice !== null && (
                <p className="deps-ext-note" role="status">
                  {paddleNotice}
                </p>
              )}
              {paddleStatusError !== null && (
                <ErrorNote
                  title={tr("查询 PaddleOCR 模型状态失败")}
                  message={paddleStatusError}
                  onDismiss={() => setPaddleStatusError(null)}
                />
              )}
              {paddleError !== null && (
                <ErrorNote
                  title={tr("增强 OCR 模型安装失败")}
                  message={paddleError}
                  hint={describeChapterOcrError(paddleError)}
                  onDismiss={() => setPaddleError(null)}
                />
              )}
            </div>
          </div>
        </section>

        {/*
          去重：官方获取入口的主入口已上移到组件卡片（见 DepsWizardCard 的
          compact「官网/下载」按钮 + 可折叠 URL）。这里不再重复渲染 ExternalToolsSection
          （避免同页出现 4 套重复按钮/URL），只保留许可与分发边界说明 + 探测明细。
        */}
        <details className="cd-diagnostics">
          <summary>{tr("开源许可与说明")}</summary>
          <ul className="notes" style={{ marginTop: 10 }}>
            <li>
              {tr("Blushift 以")} <code>GPL-3.0-or-later</code> {tr("开源发布；随包组件遵循各自许可。")}
            </li>
            <li>{tr("MakeMKV 为 GuinpinSoft 专有组件，需自行安装（UHD / AACS2 需 ≥ v2.0.0）。")}</li>
            <li>
              {tr("Windows 安装包暂未签名，首次运行可能出现 SmartScreen 提示；核对 SHA-256 后可选择「仍要运行」。")}
            </li>
          </ul>
        </details>

        {/* 紧凑折叠：路径解析与原始探测快照 */}
        <details className="cd-diagnostics">
          <summary>{tr("路径与检测详情（{0} 项）", probeSummary.total)}</summary>
          <div className="card" style={{ marginTop: 8 }}>
            <div className="card-head">
              <h3 className="card-title">{tr("可执行路径解析")}</h3>
              <button
                type="button"
                className="btn small ghost"
                onClick={() => void loadResolve()}
                disabled={resolveBusy}
              >
                {resolveBusy ? tr("解析中…") : tr("重新解析")}
              </button>
            </div>
            <dl className="kv">
              <div className="kv-row">
                <dt>mpv.exe</dt>
                <dd className="mono">
                  {resolveState.status === "loading"
                    ? tr("解析中…")
                    : (resolveState.mpv ?? tr("未找到"))}
                </dd>
              </div>
              <div className="kv-row">
                <dt>JAVA_HOME</dt>
                <dd className="mono">
                  {resolveState.status === "loading"
                    ? tr("解析中…")
                    : (resolveState.jre ?? tr("未找到（BD-J 菜单需要 Temurin JRE 8）"))}
                </dd>
              </div>
              {status?.depsRoot != null && (
                <div className="kv-row">
                  <dt>{tr("依赖根目录")}</dt>
                  <dd className="mono deps-path" title={status.depsRoot}>
                    {status.depsRoot}
                  </dd>
                </div>
              )}
              {status?.manifestPath != null && (
                <div className="kv-row">
                  <dt>{tr("安装清单")}</dt>
                  <dd className="mono deps-path" title={status.manifestPath}>
                    {status.manifestPath}
                  </dd>
                </div>
              )}
              {status?.portableDepsRoot != null && (
                <div className="kv-row">
                  <dt>{tr("便携依赖目录")}</dt>
                  <dd className="mono deps-path" title={status.portableDepsRoot}>
                    {status.portableDepsRoot}
                  </dd>
                </div>
              )}
            </dl>
            {resolveState.error !== null && (
              <ErrorNote
                title={tr("依赖路径解析失败")}
                message={resolveState.error}
                onDismiss={() => setResolveState((current) => ({ ...current, error: null }))}
              />
            )}

            {probe !== null && probe.length > 0 && probeSummary.structured && (
              <ul className="probe-list" aria-label={tr("依赖探测结果")} style={{ marginTop: 10 }}>
                {probe.map((row) =>
                  row.kind === "structured" ? (
                    <li key={row.key} className="probe-row">
                      <span className={`probe-badge ${row.state}`}>
                        {PROBE_STATE_LABELS[row.state]}
                      </span>
                      <div className="probe-body">
                        <div className="probe-line">
                          <span className="probe-label">{row.label}</span>
                          {row.version !== null && (
                            <span className="probe-version">v{row.version}</span>
                          )}
                        </div>
                        {row.detail !== "" && <div className="probe-detail">{row.detail}</div>}
                        {row.path !== null && (
                          <div className="probe-path" title={row.path}>
                            {row.path}
                          </div>
                        )}
                      </div>
                    </li>
                  ) : (
                    <li key={row.key} className="probe-legacy-row">
                      {row.text}
                    </li>
                  ),
                )}
              </ul>
            )}

            {probe !== null && probe.length > 0 && !probeSummary.structured && (
              <ul className="probe-list legacy" aria-label={tr("依赖探测结果")} style={{ marginTop: 10 }}>
                {probe.map((row) =>
                  row.kind === "legacy" ? <li key={row.key}>{row.text}</li> : null,
                )}
              </ul>
            )}
          </div>
        </details>
      </div>
    </div>
  );
}
