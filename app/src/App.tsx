import appManifest from "../package.json" with { type: "json" };
import { tr } from "./i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import type { MouseEvent as ReactMouseEvent } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useLanguage } from "./i18n/useLanguage";
import { useAppearance } from "./lib/appearance";
import { useDriveHardware } from "./hooks/useDriveHardware";
import { OpenCaptureContext } from "./components/ExistingCaptureHint";
import { CaptureHistoryPanel } from "./components/CaptureHistoryPanel";
import { AdvancedPanel } from "./components/AdvancedPanel";
import { HeadlessSettingsCard } from "./components/HeadlessSettingsCard";
import { BlushiftWordmark } from "./components/BlushiftWordmark";
import { DepsPanel } from "./components/DepsPanel";
import { DiscEventsProvider } from "./components/DiscEventsProvider";
import { DriveWorkspacePanel } from "./components/DriveWorkspacePanel";
import { GlobalRipBar } from "./components/GlobalRipBar";
import {
  GlobalTaskMonitorProvider,
  useGlobalTaskMonitor,
} from "./components/GlobalTaskMonitor";
import type { GlobalActiveRipItem, GlobalTargetSection } from "./components/GlobalTaskMonitor";
import { LogsDialog } from "./components/LogsDialog";
import { MediaIcon } from "./components/MediaStart";
import { OpticalHub } from "./components/OpticalHub";
import type { OpticalHubFocusRequest } from "./components/OpticalHub";
import type { OpticalMediaMode } from "./lib/opticalMedia";
import type { PlayStationActivity } from "./components/PlatformSupportCard";
import { PlayerEventsProvider, usePlayerEventsContext } from "./components/PlayerEventsProvider";
import { ToastProvider, ToastStack, useNotificationHistory, useToast } from "./components/Toast";
import { WindowControls } from "./components/WindowControls";
import { HostCapabilitiesProvider } from "./lib/hostCapabilities";
import { discProbePhaseLabel } from "./lib/bdrip";
import { formatDriveBadge, normalizeDriveId } from "./lib/format";
import { appInfo, probeEnvironmentRaw } from "./lib/ipc";
import { TAB_ALIASES } from "./lib/navigation";
import type { ActiveTabId } from "./lib/navigation";
import { normalizeProbe, summarizeProbe } from "./lib/probe";
import type { ProbeRow } from "./lib/probe";
import type { AppInfo, DiscInfoDto } from "./lib/types";
import "./App.css";
import "./FlatTheme.css";
import "./Controls.css";

interface SectionSpec {
  id: ActiveTabId;
  label: string;
  title: string;
  icon: string;
}

const SECTIONS: readonly SectionSpec[] = [
  { id: "automatic", get label() { return tr("自动备份"); }, get title() { return tr("自动备份"); }, icon: "M20 9a8.5 8.5 0 0 0-14-3L3 9m0-5v5h5m-4 6a8.5 8.5 0 0 0 14 3l3-3m-5 0h5v5M12 8v4l2 1" },
  { id: "history", get label() { return tr("抓取记录"); }, get title() { return tr("抓取记录"); }, icon: "M3.5 10a8.5 8.5 0 1 1 2.1 7.8M3 5.5v5h5M12 7v5l3.2 2.1" },
  { id: "advanced", get label() { return tr("高级设置"); }, get title() { return tr("高级工具与设置"); }, icon: "M3 7h9m5 0h4M3 17h4m5 0h9M12 4.5h5v5h-5ZM7 14.5h5v5H7Z" },
  { id: "deps", get label() { return tr("运行环境"); }, get title() { return tr("运行环境"); }, icon: "m12 3 10 5-10 5L2 8Zm-10 9 10 5 10-5M2 16l10 5 10-5" },
];

type InfoState = "loading" | "ready" | "error";

/**
 * 运行时判定统一使用 Tauri 官方 `isTauri()`（初始化脚本写入 `globalThis.isTauri`），
 * 与 WindowControls 同一口径；不再嗅探内部对象 `__TAURI_INTERNALS__`。
 */
const IS_TAURI_RUNTIME = isTauri();

/**
 * 无边框窗口拖拽区的排除选择器：这些元素上的按下/双击不触发窗口拖动或最大化，
 * 保证按钮、链接、输入框与右上角窗口控制（`data-window-controls`）保持原本交互。
 */
const WINDOW_DRAG_EXCLUDE_SELECTOR =
  "button, a, input, select, textarea, [role='button'], [data-window-controls]";

function isWindowDragExcluded(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest(WINDOW_DRAG_EXCLUDE_SELECTOR) !== null;
}

/**
 * 旧版页面 / 全局任务目标 → 当前导航页 id 的归一化入口。
 *
 * 映射表见 `lib/navigation.ts` 的 {@link TAB_ALIASES}。
 * `logs` 已不再是导航页（运行日志通过弹窗显示）：`navigate` 会在归一化前拦截并打开弹窗；
 * 未登记的目标统一兜底到「光盘」页。
 */
function normalizeTabId(id: GlobalTargetSection | ActiveTabId): ActiveTabId {
  return TAB_ALIASES[id] ?? "media";
}

function App() {
  const { language } = useLanguage();
  useEffect(() => {
    if (IS_TAURI_RUNTIME) {
      void invoke("shell_set_language", { language }).catch((error) => console.warn("Shell language", error));
    }
  }, [language]);

  return (
    <HostCapabilitiesProvider>
      <ToastProvider>
        <PlayerEventsProvider>
          <DiscEventsProvider>
            <GlobalTaskMonitorProvider>
              <AppShell />
            </GlobalTaskMonitorProvider>
          </DiscEventsProvider>
        </PlayerEventsProvider>
      </ToastProvider>
    </HostCapabilitiesProvider>
  );
}

function AppShell() {
  const [appearance, setAppearance] = useAppearance();
  const hardware = useDriveHardware();
  const toast = useToast();
  const { unreadCount } = useNotificationHistory();
  const { noteSessionPid } = usePlayerEventsContext();
  const {
    activeRips,
    activeProbes,
    leases,
    brandState,
    brandReason,
    acknowledgeBrandError,
    cancelRipItem,
    cancelProbeById,
  } = useGlobalTaskMonitor();

  const [info, setInfo] = useState<AppInfo | null>(null);
  const [infoState, setInfoState] = useState<InfoState>("loading");
  const [active, setActive] = useState<ActiveTabId>("media");
  // 导航和光驱选择共用媒体页的状态，切换到设置时仍保留各媒体的任务和草稿。
  const [mediaNav, setMediaNav] = useState<HTMLDivElement | null>(null);
  const [mediaToolbar, setMediaToolbar] = useState<HTMLDivElement | null>(null);
  // 标签页 keep-alive：首次访问后常驻挂载，切页仅切换 hidden，绝不卸载丢状态
  const [visited, setVisited] = useState<ReadonlySet<ActiveTabId>>(
    () => new Set<ActiveTabId>(["media"]),
  );
  // 侧栏日志入口打开弹窗，关闭时回到原先的媒体任务。
  const [logsOpen, setLogsOpen] = useState(false);
  const logsTriggerRef = useRef<HTMLButtonElement | null>(null);

  const closeLogsDialog = useCallback(() => setLogsOpen(false), []);

  const [psActivity, setPsActivity] = useState<PlayStationActivity | null>(null);
  const focusSeqRef = useRef(0);
  const [hubFocus, setHubFocus] = useState<OpticalHubFocusRequest | null>(null);

  const navigate = useCallback((rawId: GlobalTargetSection | ActiveTabId) => {
    // 旧的 `logs` 目标同样打开日志弹窗。
    if (rawId === "logs") {
      setLogsOpen(true);
      return;
    }
    const id = normalizeTabId(rawId);
    setActive(id);
    setVisited((prev) => (prev.has(id) ? prev : new Set(prev).add(id)));
  }, []);

  const [historyJob, setHistoryJob] = useState<string | null>(null);
  const openCapture = useCallback((jobId: string) => {
    setHistoryJob(jobId);
    navigate("history");
  }, [navigate]);
  const clearHistoryJob = useCallback(() => setHistoryJob(null), []);

  const focusOpticalDrive = useCallback(
    (drive: string | null, mediaMode?: OpticalMediaMode, media?: DiscInfoDto) => {
      focusSeqRef.current += 1;
      setHubFocus({
        seq: focusSeqRef.current,
        // 盘符归一化（Windows "F" / Linux "sr0"）；null/无法识别 = 无物理光驱，
        // OpticalHub 据此切到 LOCAL 本地媒体工作区，绝不猜测当前/第一台光驱。
        drive: normalizeDriveId(drive),
        mediaMode,
        media,
      });
      navigate("media");
    },
    [navigate],
  );

  const handleSelectRipItem = useCallback(
    (item: GlobalActiveRipItem) => {
      // ISO 和目录回到本地工作区，避免选中另一台正在工作的光驱。
      const mode: OpticalMediaMode = item.kind === "cdRip" ? "cd" : "video";
      const drive = normalizeDriveId(item.drive);
      focusOpticalDrive(drive, drive === null ? undefined : mode);
    },
    [focusOpticalDrive],
  );

  useEffect(() => {
    setVisited((prev) => (prev.has(active) ? prev : new Set(prev).add(active)));
  }, [active]);

  const [probe, setProbe] = useState<ProbeRow[] | null>(null);
  const [probeAt, setProbeAt] = useState<Date | null>(null);
  const [probeStale, setProbeStale] = useState(false);
  const [probeBusy, setProbeBusy] = useState(false);
  const probeBusyRef = useRef(false);

  useEffect(() => {
    if (!IS_TAURI_RUNTIME) {
      setInfo({ name: "Blushift", version: appManifest.version, platform: "preview" });
      setInfoState("ready");
      return;
    }
    let cancelled = false;
    appInfo()
      .then((value) => {
        if (cancelled) return;
        setInfo(value);
        setInfoState("ready");
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setInfoState("error");
        toast.pushError(tr("无法读取应用信息"), error, undefined, "system");
      });
    return () => {
      cancelled = true;
    };
  }, [toast]);

  const runProbe = useCallback(async () => {
    if (!IS_TAURI_RUNTIME) return;
    if (probeBusyRef.current) return;
    probeBusyRef.current = true;
    setProbeBusy(true);
    try {
      const raw = await probeEnvironmentRaw();
      setProbe(normalizeProbe(raw));
      setProbeAt(new Date());
      setProbeStale(false);
    } catch (error) {
      setProbeStale(true);
      toast.pushError(tr("环境探测失败"), error, undefined, "task");
    } finally {
      probeBusyRef.current = false;
      setProbeBusy(false);
    }
  }, [toast]);

  const refreshProbe = useCallback(() => {
    void runProbe();
  }, [runProbe]);

  const openEnvironment = useCallback(() => {
    navigate("deps");
    if (probeAt === null && !probeBusy && IS_TAURI_RUNTIME) void runProbe();
  }, [navigate, probeAt, probeBusy, runProbe]);

  // 无边框窗口拖拽：顶栏空白处按下即拖动窗口，双击空白标题区切换最大化。
  // 与 Tauri 自带 data-tauri-drag-region 的实现一致，用 mousedown 的 detail 区分单击/双击：
  // Windows 上 startDragging 会进入系统移动循环，双击需在 mousedown 阶段识别，否则 dblclick 会丢。
  const handleTopbarMouseDown = useCallback((event: ReactMouseEvent<HTMLElement>) => {
    if (!IS_TAURI_RUNTIME || event.button !== 0) return;
    if (event.detail !== 1 && event.detail !== 2) return;
    if (isWindowDragExcluded(event.target)) return;
    event.preventDefault();
    const currentWindow = getCurrentWindow();
    if (event.detail === 2) {
      void currentWindow
        .toggleMaximize()
        .catch((error: unknown) => console.error("顶栏双击最大化失败", error));
      return;
    }
    void currentWindow
      .startDragging()
      .catch((error: unknown) => console.error("顶栏拖动窗口失败", error));
  }, []);

  const handlePlaybackStarted = useCallback(
    (pid: number | null) => {
      noteSessionPid(pid);
      navigate("media");
    },
    [navigate, noteSessionPid],
  );

  const current = SECTIONS.find((s) => s.id === active);
  const summary = summarizeProbe(probe);
  const envTone = probeBusy
    ? "loading"
    : probeStale
      ? "warn"
      : summary.issues > 0
        ? "error"
        : summary.structured && summary.total > 0
          ? "ok"
          : "neutral";

  const envLabel = probeBusy
    ? tr("检测环境中…")
    : probeAt === null
      ? tr("检测运行环境")
      : summary.structured && summary.issues > 0
        ? tr("环境 {0} 项异常", summary.issues)
        : tr("环境就绪");

  const environmentTitle = [
    probeStale ? tr("运行环境需要重新检测") : envLabel,
    infoState === "ready" && info ? `Blushift ${info.version} · ${info.platform}` : null,
  ].filter(Boolean).join(" · ");

  // 已有完整任务进度栏时，顶栏不再重复显示同一光驱。失效的占用记录始终保留。
  const visibleLeases = leases.filter((lease) => {
    if (lease.stale) return true;
    const drive = normalizeDriveId(lease.drive);
    if (psActivity?.drive && normalizeDriveId(psActivity.drive) === drive) return false;
    return !activeRips.some((item) => item.drive && normalizeDriveId(item.drive) === drive);
  });
  const showPsActivity = psActivity && (brandState === "idle" || brandState === "probing" || brandState === "playing");

  const sectionButton = (sec: SectionSpec) => {
    const isActive = sec.id === active || (sec.id === "advanced" && active === "disc");
    return (
      <button
        key={sec.id}
        type="button"
        className={isActive ? "bs-nav-item is-active" : "bs-nav-item"}
        aria-current={isActive ? "page" : undefined}
        title={sec.id === "deps" ? environmentTitle : sec.title}
        onClick={sec.id === "deps" ? openEnvironment : () => navigate(sec.id)}
      >
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor"
          strokeLinejoin="round" strokeLinecap="round" strokeWidth="1.7" aria-hidden="true">
          <path d={sec.icon} />
        </svg>
        <span className="bs-nav-text">{sec.label}</span>
        {sec.id === "deps" && (envTone === "warn" || envTone === "error") && (
          <span className="bs-env-dot" role="img" aria-label={environmentTitle} />
        )}
      </button>
    );
  };

  return (
    <div className="app-shell bs-shell">
      <aside className="sidebar bs-sidebar">
        <BlushiftWordmark
          state={showPsActivity ? "ripping" : brandState}
          reason={showPsActivity ? psActivity.label : brandReason}
          onViewError={() => {
            acknowledgeBrandError();
            setLogsOpen(true);
          }}
        />

        <nav className="bs-nav" aria-label={tr("主导航")}>
          <div className="bs-nav-group">
            <div className="bs-nav-heading bs-sources-heading">
              <span>{tr("来源")}</span>
              <button type="button" className="drive-refresh" aria-label={tr("刷新光驱列表")}
                title={tr("查找新设备，更新盘片状态")} aria-busy={hardware.drivesBusy}
                disabled={hardware.drivesBusy} onClick={() => void hardware.loadDrives("refresh")}>
                <MediaIcon kind="refresh" small />
              </button>
            </div>
            <div ref={setMediaNav} className="media-modes" />
            {SECTIONS.filter(({ id }) => id === "automatic").map(sectionButton)}
          </div>
          <div className="bs-nav-group bs-secondary">
            <span className="bs-nav-heading">{tr("管理")}</span>
            {SECTIONS.filter(({ id }) => id !== "automatic").map(sectionButton)}
            <button
              ref={logsTriggerRef}
              type="button"
              className="bs-nav-item"
              onClick={() => setLogsOpen(true)}
              title={
                unreadCount > 0
                  ? tr("运行日志 · {0} 条未读", unreadCount)
                  : tr("运行日志")
              }
              aria-label={
                unreadCount > 0 ? tr("日志：{0} 条未读通知", unreadCount) : tr("日志")
              }
              aria-haspopup="dialog"
              aria-expanded={logsOpen}
            >
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor"
                strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M5 3h14v18H5zM9 8h6M9 12h6M9 16h3" />
              </svg>
              <span className="bs-nav-text">{tr("日志")}</span>
              {unreadCount > 0 && (
                <span className="bs-nav-count" aria-hidden="true">
                  {unreadCount > 99 ? "99+" : unreadCount}
                </span>
              )}
            </button>
          </div>
        </nav>

        <GlobalRipBar
          items={activeRips}
          onSelectItem={handleSelectRipItem}
          onCancelItem={cancelRipItem}
          playStation={psActivity}
          onSelectPlayStation={(drive) => focusOpticalDrive(drive, "ps")}
        />
      </aside>

      <div className="bs-workspace-col">
        {/* 无边框窗口：顶栏空白处按下拖动窗口，双击空白标题区切换最大化（交互元素除外）；
            右上角只保留窗口控制按钮，避免与页面操作争夺热区。 */}
        <header className="bs-topbar" onMouseDown={handleTopbarMouseDown}>
          <div className="bs-topbar-left">
            <div className="media-toolbar" ref={setMediaToolbar} hidden={active !== "media"} />
            {current && <h1 className="bs-page-title">{current.title}</h1>}
            {active === "disc" && <h1 className="bs-page-title">{tr("批量诊断")}</h1>}
            {visibleLeases.length > 0 && (
              <div className="bs-lease-pills" aria-label={tr("光驱活动")}>
                {visibleLeases.map((lease) => (
                  <button
                    key={lease.drive}
                    type="button"
                    className={`bs-lease-pill${lease.stale ? " is-stale" : ""}`}
                    onClick={() => focusOpticalDrive(lease.drive)}
                    title={
                      lease.stale
                        ? tr("{0} {1} · 检查光驱", formatDriveBadge(lease.drive), lease.kindLabel)
                        : tr("{0} {1} · 已持续 {2}s", formatDriveBadge(lease.drive), lease.kindLabel, lease.heldForSeconds)
                    }
                  >
                    <strong className="bs-lease-drive">{formatDriveBadge(lease.drive)}</strong>
                    <span>{lease.kindLabel}</span>
                    {lease.stale && <span className="bs-lease-pill-stale">{tr("检查光驱")}</span>}
                    {lease.percent !== null && (
                      <span className="bs-lease-progress">{Math.round(lease.percent)}%</span>
                    )}
                  </button>
                ))}
              </div>
            )}
          </div>

          <div className="bs-topbar-right">
            <WindowControls />
          </div>
        </header>

        {/* 非光盘页时的后台多盘标题探测提示带 */}
        {active !== "media" && activeProbes.length > 0 && (
          <div className="bs-global-probe-strip" role="status">
            {activeProbes.map((pr) => (
              <div key={pr.probeId} className="bs-probe-lane">
                <span className="bs-probe-drive">
                  {pr.drive !== null ? formatDriveBadge(pr.drive) : "DISC"}
                </span>
                <span>{tr("读取视频 · {0}", discProbePhaseLabel(pr.phase))}</span>
                <span className="bs-policy-text">{pr.message}</span>
                <div className="bs-probe-actions">
                  <button
                    type="button"
                    className="bs-deck-btn bs-deck-btn-sm"
                    onClick={() => {
                      const drive = normalizeDriveId(pr.drive);
                      if (drive !== null) {
                        focusOpticalDrive(drive, "video");
                      } else {
                        // 镜像/目录来源的标题探测没有物理光驱：聚焦 LOCAL 工作区，
                        // 不把当前光驱选择改成第一台（旧行为会跳错盘并丢掉已有选择）。
                        focusOpticalDrive(null);
                      }
                    }}
                  >
                    {tr("查看")}
                  </button>
                  <button
                    type="button"
                    className="bs-deck-btn bs-deck-btn-sm bs-deck-btn-danger"
                    onClick={() => void cancelProbeById(pr.probeId)}
                  >
                    {tr("取消")}
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}

        {/* 主工作区（保留 visited + page-slot 状态持久化） */}
        <main className="main bs-main">
          {visited.has("media") && (
            <div className="page-slot" hidden={active !== "media"}>
              <OpenCaptureContext.Provider value={openCapture}>
                <OpticalHub
                  hardware={hardware}
                  active={active === "media"}
                  onOpen={() => navigate("media")}
                  onGoToHardware={() => navigate("disc")}
                  navSlot={mediaNav}
                  toolbarSlot={mediaToolbar}
                  probe={probe}
                  probeBusy={probeBusy}
                  onRefreshProbe={refreshProbe}
                  onGoToDeps={() => navigate("deps")}
                  focusRequest={hubFocus}
                  onPlayStationActivity={setPsActivity}
                />
              </OpenCaptureContext.Provider>
            </div>
          )}
          {visited.has("history") && (
            <div className="page-slot" hidden={active !== "history"}>
              <CaptureHistoryPanel active={active === "history"} onMedia={() => focusOpticalDrive(null)}
                requestedJobId={historyJob} onRequestHandled={clearHistoryJob} />
            </div>
          )}
          {visited.has("automatic") && (
            <div className="page-slot" hidden={active !== "automatic"}>
              <OpenCaptureContext.Provider value={openCapture}>
                <HeadlessSettingsCard />
              </OpenCaptureContext.Provider>
            </div>
          )}
          {visited.has("disc") && (
            <div className="page-slot" hidden={active !== "disc"}>
              <DriveWorkspacePanel
                hardware={hardware}
                active={active === "disc"}
                onPlaybackStarted={handlePlaybackStarted}
                probe={probe}
                onGoToDeps={() => navigate("deps")}
                onGoToMedia={focusOpticalDrive}
                onGoToAdvanced={() => navigate("advanced")}
              />
            </div>
          )}
          {visited.has("advanced") && (
            <div className="page-slot" hidden={active !== "advanced"}>
              <AdvancedPanel
                appearance={appearance}
                onAppearanceChange={setAppearance}
                onGoToHardware={() => navigate("disc")}
                onGoToDeps={() => navigate("deps")}
                onOpenLogs={() => setLogsOpen(true)}
              />
            </div>
          )}
          {visited.has("deps") && (
            <div className="page-slot" hidden={active !== "deps"}>
              <DepsPanel
                platform={info?.platform ?? null}
                probe={probe}
                probeAt={probeAt}
                probeStale={probeStale}
                busy={probeBusy}
                onRefresh={refreshProbe}
              />
            </div>
          )}
        </main>
        <ToastStack />
      </div>

      {/* 运行日志弹窗：从顶栏「日志」按钮打开，复用 LogsPanel（不再占用左侧导航/page-slot）。 */}
      {logsOpen && <LogsDialog onClose={closeLogsDialog} returnFocusRef={logsTriggerRef} />}
    </div>
  );
}

export default App;
