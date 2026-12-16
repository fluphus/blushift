import { labels, tr } from "../i18n/text.ts";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { SearchBar } from "./SearchBar";
import { copyText } from "../lib/clipboard";
import { formatBytes, formatTime, parseErrorCode } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  describeLogError,
  dialogPickFolder,
  logsClear,
  logsExport,
  logsOpenDir,
  logsTail,
  toErrorMessage,
} from "../lib/ipc";
import type { LogEntryDto, LogLevel, LogsTailDto } from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { usePlayerEventsContext } from "./PlayerEventsProvider";
import { useNotificationHistory, useToast } from "./Toast";
import type { ToastKind, ToastNotification, ToastSource } from "./Toast";

type LogChannel = "all" | "backend" | "deps" | "player" | "notifications";
/** 后端日志 target 只能映射到两个真实日志通道（通知通道不来自后端日志）。 */
type LogSourceChannel = "backend" | "deps";

const LEVEL_OPTIONS: ReadonlyArray<{ value: "" | LogLevel; label: string }> = [
  { value: "", get label() { return tr("全部等级"); } },
  { value: "error", get label() { return tr("仅错误"); } },
  { value: "warn", get label() { return tr("警告及以上"); } },
  { value: "info", get label() { return tr("信息及以上"); } },
  { value: "debug", get label() { return tr("含调试"); } },
];

const LIMIT_OPTIONS = [100, 200, 500] as const;

const LEVEL_BADGES: Record<LogLevel, string> = {
  error: "badge error",
  warn: "badge warn",
  info: "badge ok",
  debug: "badge neutral",
};

const LEVEL_LABELS: Record<LogLevel, string> = labels({
  error: "错误",
  warn: "警告",
  info: "信息",
  debug: "调试",
});

/** 应用内通知（toast 归档）的类型徽标与文案。 */
const NOTIFICATION_BADGES: Record<ToastKind, string> = {
  error: "badge error",
  warn: "badge warn",
  info: "badge neutral",
  success: "badge ok",
};

const NOTIFICATION_LABELS: Record<ToastKind, string> = labels({
  error: "错误",
  warn: "警告",
  info: "信息",
  success: "成功",
});

/** 通知来源分类（与 Toast 默认消失策略一致）：用户即时 / 人工长任务 / 系统自动。 */
const SOURCE_LABELS: Record<ToastSource, string> = labels({
  user: "用户",
  task: "任务",
  system: "系统",
});

const SOURCE_HINTS: Record<ToastSource, string> = labels({
  user: "操作即时提示",
  task: "任务结果",
  system: "系统通知",
});

const AUTO_FOLLOW_INTERVAL_MS = 3000;
const COPY_FEEDBACK_MS = 1500;

/**
 * 后端 `target` → 分流通道的**显式映射**（不再用 message/URL 正则猜 API）。
 *
 * 后端写日志时 `target` 是固定枚举（app / cd / deps / disc / drive.* / logging /
 * makemkv / player / thumbnail …）：
 * - `deps`：依赖安装、KEYDB、DriveOffsets、更新检查等联网/数据写入路径；
 * - 其它：本地后端核心（设备、播放器控制、探测/诊断等）。
 *
 * 新增后端 target 时在这里登记；未登记的 target 默认归后端（日志原文始终可见，不会丢）。
 */
const LOG_TARGET_CHANNELS: Readonly<Record<string, LogSourceChannel>> = {
  app: "backend",
  cd: "backend",
  child_registry: "backend",
  deps: "deps",
  disc: "backend",
  "drive.mode": "backend",
  "drive.preflight": "backend",
  "drive.self_test": "backend",
  "drive.standard": "backend",
  logging: "backend",
  makemkv: "backend",
  "makemkv.probe": "backend",
  player: "backend",
  thumbnail: "backend",
};

function logChannelForTarget(target: string): LogSourceChannel {
  return LOG_TARGET_CHANNELS[target] ?? "backend";
}

function formatTimestamp(ts: string): string {
  const date = new Date(ts);
  if (Number.isNaN(date.getTime())) return ts;
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(
    date.getHours(),
  )}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

function formatEntryText(entry: LogEntryDto): string {
  const context = entry.context === undefined ? "" : tr("\n上下文：{0}", entry.context);
  return `${entry.ts} [${entry.level.toUpperCase()}] ${entry.target}: ${entry.message}${context}`;
}

/** 通知历史「复制」文本：时间 + 类型/来源 + 标题/正文/详情。 */
function formatNotificationText(notification: ToastNotification): string {
  const head = `${formatTimestamp(notification.ts)} [${
    NOTIFICATION_LABELS[notification.kind]
  }/${SOURCE_LABELS[notification.source]}]`;
  return [head, notification.title, notification.message, notification.detail]
    .filter((part): part is string => part !== null && part !== "")
    .join("\n");
}

/** 导出路径拆成「目录 + 文件名」（兼容 `\`/`/`；末尾分隔符忽略）。 */
function splitExportPath(path: string): { dir: string; fileName: string } {
  const trimmed = path.replace(/[\\/]+$/, "");
  const index = Math.max(trimmed.lastIndexOf("\\"), trimmed.lastIndexOf("/"));
  if (index < 0) return { dir: "", fileName: trimmed };
  const dir = index === 2 && trimmed[1] === ":" ? `${trimmed.slice(0, 2)}\\` : trimmed.slice(0, index);
  return { dir, fileName: trimmed.slice(index + 1) };
}

const EXPORT_FILE_NAME_FALLBACK = "blushift-logs.jsonl";

/**
 * 全局运行日志工作台（后端核心 / 依赖与网络 / 播放器事件三路分流，固定视口不深滚，错误码原文可复制）。
 *
 * 分流规则：只按后端日志条目自带的 `target` 显式映射，不解析 message/URL 猜测来源。
 */
export function LogsPanel() {
  const { can } = useHostCapabilities();
  const canOpenLogDir = can("logs_open_dir");
  const canExport = can("logs_export");
  const canClear = can("logs_clear");
  const playerEvents = usePlayerEventsContext();
  const { markAllNotificationsRead, clearNotifications } = useToast();
  const { notifications, unreadCount: notificationUnread } = useNotificationHistory();
  const [channel, setChannel] = useState<LogChannel>("all");
  const [snapshot, setSnapshot] = useState<LogsTailDto | null>(null);
  const [entryLevel, setEntryLevel] = useState<"" | LogLevel>("");
  const [queryInput, setQueryInput] = useState("");
  const [appliedQuery, setAppliedQuery] = useState("");
  const [limit, setLimit] = useState<number>(200);
  const [autoFollow, setAutoFollow] = useState(true);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const [exportPath, setExportPath] = useState("");
  const [pendingClear, setPendingClear] = useState(false);
  const [busyAction, setBusyAction] = useState<"export" | "clear" | "open" | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const refreshBusyRef = useRef(false);
  const copyTimerRef = useRef<number | null>(null);
  const noticeTimerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      mountedRef.current = false;
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
      if (noticeTimerRef.current !== null) window.clearTimeout(noticeTimerRef.current);
    },
    [],
  );

  // 进入「通知」tab 即视为已读（历史保留）；停留在该 tab 期间新到达的通知也立即清未读。
  useEffect(() => {
    if (channel !== "notifications") return;
    markAllNotificationsRead();
  }, [channel, markAllNotificationsRead, notificationUnread]);

  const showNotice = useCallback((text: string) => {
    setActionNotice(text);
    if (noticeTimerRef.current !== null) window.clearTimeout(noticeTimerRef.current);
    noticeTimerRef.current = window.setTimeout(() => {
      noticeTimerRef.current = null;
      setActionNotice(null);
    }, 6000);
  }, []);

  const refresh = useCallback(async () => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    if (refreshBusyRef.current) return;
    refreshBusyRef.current = true;
    setLoading(true);
    try {
      const value = await logsTail({
        limit,
        level: entryLevel === "" ? null : entryLevel,
        query: appliedQuery.trim() === "" ? null : appliedQuery.trim(),
      });
      if (!mountedRef.current) return;
      setSnapshot(value);
      setLoadError(null);
    } catch (error) {
      if (!mountedRef.current) return;
      setLoadError(toErrorMessage(error));
    } finally {
      refreshBusyRef.current = false;
      if (mountedRef.current) setLoading(false);
    }
  }, [appliedQuery, entryLevel, limit]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (!autoFollow) return;
    const timer = window.setInterval(() => {
      void refresh();
    }, AUTO_FOLLOW_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, [autoFollow, refresh]);

  const handleCopyText = useCallback(async (key: string, text: string) => {
    const ok = await copyText(text);
    if (!ok) {
      setActionError(tr("复制失败：剪贴板不可用，请展开上下文后手动选择复制。"));
      return;
    }
    setCopiedKey(key);
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null;
      setCopiedKey(null);
    }, COPY_FEEDBACK_MS);
  }, []);

  const runAction = useCallback(
    async (key: "export" | "clear" | "open", action: () => Promise<void>) => {
      if (busyAction !== null) return;
      setBusyAction(key);
      setActionError(null);
      try {
        await action();
      } catch (error) {
        setActionError(toErrorMessage(error));
      } finally {
        if (mountedRef.current) setBusyAction(null);
      }
    },
    [busyAction],
  );

  const handleExport = useCallback(() => {
    const path = exportPath.trim();
    if (path === "") {
      setActionError(tr("请填写导出文件的完整路径。"));
      return;
    }
    void runAction("export", async () => {
      const result = await logsExport(path);
      showNotice(
        tr("已导出 {0} 条日志（{1}）：{2}", result.entries, formatBytes(result.bytes), result.path),
      );
    });
  }, [exportPath, runAction, showNotice]);

  const handleClear = useCallback(() => {
    void runAction("clear", async () => {
      const result = await logsClear();
      setPendingClear(false);
      const warning = result.warning === null ? "" : tr("（提示：{0}）", result.warning);
      showNotice(
        tr("已清空 {0} 条内存日志{1}{2}", result.clearedEntries, result.deletedFiles.length > 0 ? tr("，删除 {0} 个持久化文件", result.deletedFiles.length) : "", warning),
      );
      await refresh();
    });
  }, [refresh, runAction, showNotice]);

  const handleOpenDir = useCallback(() => {
    void runAction("open", async () => {
      const result = await logsOpenDir();
      showNotice(result.message);
    });
  }, [runAction, showNotice]);

  /**
   * 「选择目录…」：导出文件尚不存在（不能用「必须已存在」的文件选择器），因此选**保存目录**
   * 再拼出目标文件名：保留已输入的文件名（.jsonl/.txt/.log），否则用默认 `blushift-logs.jsonl`。
   *
   * 取消 = `null` 不提示；只写回输入框，**不自动导出**（导出仍由「导出」按钮按现有校验触发）；
   * 选择器不可用/路径过长：写入页内可复制错误（ErrorNote），仍可手输。
   */
  const pickExportDir = useCallback(async () => {
    const { dir, fileName } = splitExportPath(exportPath.trim());
    try {
      const picked = await dialogPickFolder({
        title: tr("选择日志导出目录"),
        defaultPath: dir !== "" ? dir : null,
      });
      if (picked === null) return;
      if (!mountedRef.current) return;
      const targetDir = picked.replace(/[\\/]+$/, "");
      const targetName = /\.(jsonl|txt|log)$/i.test(fileName)
        ? fileName
        : EXPORT_FILE_NAME_FALLBACK;
      const nextPath = `${targetDir}\\${targetName}`;
      setExportPath(nextPath);
      setActionError(null);
      showNotice(tr("已选择导出路径：{0}", nextPath));
    } catch (pickError) {
      if (!mountedRef.current) return;
      setActionError(toErrorMessage(pickError));
    }
  }, [exportPath, showNotice]);

  const entries = snapshot?.entries ?? [];
  const matched = snapshot?.matched ?? 0;
  const total = snapshot?.total ?? 0;

  const { backendEntries, depsEntries } = useMemo(() => {
    const backend: LogEntryDto[] = [];
    const deps: LogEntryDto[] = [];
    for (const item of entries) {
      if (logChannelForTarget(item.target) === "deps") deps.push(item);
      else backend.push(item);
    }
    return { backendEntries: backend, depsEntries: deps };
  }, [entries]);

  const visibleEntries =
    channel === "backend" ? backendEntries : channel === "deps" ? depsEntries : entries;

  const reversedPlayerEvents = useMemo(
    () => [...playerEvents.entries].reverse(),
    [playerEvents.entries],
  );

  return (
    <div className="bs-fit-page logs-panel" aria-label={tr("运行日志控制台")}>
      {/* ─── 固定顶部：Backend / 依赖与网络 / mpv 事件分流 + 过滤与导出控制栏 ─── */}
      <section className="bs-command-deck" aria-label={tr("日志筛选工具栏")}>
        <div className="bs-workflow-bar bs-subbar-compact" role="tablist" aria-label={tr("日志来源")}>
          <div className="bs-workflow-tabs">
            <button
              type="button"
              role="tab"
              aria-selected={channel === "all"}
              className={`bs-subtab ${channel === "all" ? "is-active" : ""}`}
              onClick={() => setChannel("all")}
            >
              <span>{tr("全部日志")}</span>
              <span className="badge neutral">{entries.length}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={channel === "backend"}
              className={`bs-subtab ${channel === "backend" ? "is-active" : ""}`}
              onClick={() => setChannel("backend")}
            >
              <span>{tr("应用核心")}</span>
              <span className="badge neutral">{backendEntries.length}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={channel === "deps"}
              className={`bs-subtab ${channel === "deps" ? "is-active" : ""}`}
              onClick={() => setChannel("deps")}
            >
              <span>{tr("依赖与网络")}</span>
              <span className="badge neutral">{depsEntries.length}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={channel === "player"}
              className={`bs-subtab ${channel === "player" ? "is-active" : ""}`}
              onClick={() => setChannel("player")}
            >
              <span>{tr("播放器事件")}</span>
              <span className="badge neutral">{playerEvents.entries.length}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={channel === "notifications"}
              className={`bs-subtab ${channel === "notifications" ? "is-active" : ""}`}
              onClick={() => setChannel("notifications")}
              title={tr("应用内通知历史")}
            >
              <span>{tr("通知")}</span>
              <span
                className="badge neutral"
                title={tr("通知历史 {0} 条{1}", notifications.length, notificationUnread > 0 ? tr("，未读 {0} 条", notificationUnread) : "")}
              >
                {notifications.length}
              </span>
            </button>
          </div>

          <div className="bs-workflow-meta">
            {channel === "notifications" ? (
              <span className="muted" aria-live="polite">
                {tr("通知记录（{0}）{1}", notifications.length, notificationUnread > 0 ? tr(" · 未读 {0} 条", notificationUnread) : "")}
              </span>
            ) : (
              <>
                <span className="muted" aria-live="polite">
                  {snapshot === null
                    ? tr("待读取")
                    : tr("匹配 {0} / 共 {1}", matched, total)}
                </span>
                <label className="check-row" style={{ alignItems: "center" }}>
                  <input
                    type="checkbox"
                    checked={autoFollow}
                    onChange={(event) => setAutoFollow(event.target.checked)}
                  />
                  {tr("自动跟随")}
                </label>
                <button
                  type="button"
                  className="btn small primary"
                  onClick={() => void refresh()}
                  disabled={loading}
                >
                  {loading ? tr("刷新中…") : tr("刷新")}
                </button>
              </>
            )}
          </div>
        </div>

        {channel === "notifications" ? (
          <div className="bs-command-row">
            {notifications.length > 0 && (
              <button type="button" className="btn small ghost" onClick={clearNotifications}>
                {tr("清空通知历史")}
              </button>
            )}
          </div>
        ) : channel !== "player" ? (
          <div className="bs-command-row">
            <SearchBar label={tr("日志关键词搜索")} placeholder={tr("搜索错误码、消息或关键词")} action={tr("筛选")}
              value={queryInput} onSearch={() => setAppliedQuery(queryInput)}
              onChange={(text) => {
                setQueryInput(text);
                if (!text.trim()) setAppliedQuery("");
              }}>
              <select value={entryLevel} onChange={(event) => setEntryLevel(event.target.value as "" | LogLevel)}
                aria-label={tr("日志等级")}>
                {LEVEL_OPTIONS.map((option) => (
                  <option key={option.value} value={option.value}>{option.label}</option>
                ))}
              </select>
            </SearchBar>
            <select
              className="cd-select"
              value={limit}
              onChange={(event) => setLimit(Number(event.target.value))}
              aria-label={tr("单次读取条数")}
            >
              {LIMIT_OPTIONS.map((value) => (
                <option key={value} value={value}>
                  {tr("{0} 条", value)}
                </option>
              ))}
            </select>
          </div>
        ) : (
          <div className="bs-command-row">
            <span className="muted">
              {tr("显示最近 30 条播放器事件")}
            </span>
            {playerEvents.entries.length > 0 && (
              <button
                type="button"
                className="btn small ghost"
                onClick={playerEvents.clearEntries}
              >
                {tr("清空播放事件")}
              </button>
            )}
          </div>
        )}

        {channel !== "notifications" && (
          <div className="bs-command-row">
            <span className="muted">
              {tr("目录：")}<code className="mono">{snapshot?.logDir ?? tr("（仅内存）")}</code>
            </span>
            {canOpenLogDir && (
              <button
                type="button"
                className="btn small ghost"
                onClick={handleOpenDir}
                disabled={busyAction !== null}
              >
                {tr("打开目录")}
              </button>
            )}

            {canExport && (
              <>
                <input
                  className="bs-text-input"
                  style={{ flex: 1, minWidth: 220 }}
                  value={exportPath}
                  placeholder={tr("导出路径，如 D:\\Blushift\\logs.jsonl")}
                  aria-label={tr("导出文件完整路径")}
                  spellCheck={false}
                  onChange={(event) => setExportPath(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      handleExport();
                    }
                  }}
                />
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => void pickExportDir()}
                  disabled={busyAction !== null}
                  title={tr("选择导出目录")}
                >
                  {tr("选择目录…")}
                </button>
                <button
                  type="button"
                  className="btn small"
                  onClick={handleExport}
                  disabled={busyAction !== null || exportPath.trim() === ""}
                >
                  {busyAction === "export" ? tr("导出中…") : tr("导出")}
                </button>
              </>
            )}

            {canClear && (!pendingClear ? (
              <button
                type="button"
                className="btn small danger"
                onClick={() => setPendingClear(true)}
                disabled={busyAction !== null || (total === 0 && (snapshot?.logDir ?? null) === null)}
              >
                {tr("清空日志…")}
              </button>
            ) : (
              <span className="logs-confirm" role="alert">
                <span>{tr("确认清空全部日志？")}</span>
                <button
                  type="button"
                  className="btn small danger"
                  onClick={handleClear}
                  disabled={busyAction !== null}
                >
                  {busyAction === "clear" ? tr("清空中…") : tr("确认清空")}
                </button>
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => setPendingClear(false)}
                  disabled={busyAction !== null}
                >
                  {tr("取消")}
                </button>
              </span>
            ))}
          </div>
        )}
        {channel !== "notifications" && !canOpenLogDir && !canExport && !canClear && (
          <div className="capability-note">{tr("日志导出、清空与打开目录仅桌面端可用。")}</div>
        )}

        {snapshot !== null && !snapshot.persistent && (
          <div className="logs-warning" role="status">
            {tr("日志仅保存在内存中，重启后会清空。")}
          </div>
        )}
        {snapshot?.warning !== null && snapshot?.warning !== undefined && (
          <div className="logs-warning" role="status">
            {tr("无法保存日志 · {0}", snapshot.warning)}
          </div>
        )}
        {actionNotice !== null && (
          <div className="logs-notice" role="status">
            <span>{actionNotice}</span>
            <button
              type="button"
              className="icon-close"
              aria-label={tr("关闭提示")}
              onClick={() => setActionNotice(null)}
            >
              ×
            </button>
          </div>
        )}
        {actionError !== null && (
          <ErrorNote
            title={tr("日志操作失败")}
            message={actionError}
            hint={describeLogError(actionError)}
            onDismiss={() => setActionError(null)}
          />
        )}
        {loadError !== null && (
          <ErrorNote
            title={tr("读取日志失败")}
            message={loadError}
            hint={describeLogError(loadError)}
            onDismiss={() => setLoadError(null)}
          />
        )}
      </section>

      {/* ─── 有界滚动日志流（视口内滚动，错误码原文一键复制） ─── */}
      <div className="bs-fit-pane bs-pane-scroll card logs-list-card" style={{ margin: 0 }}>
        {channel === "notifications" ? (
          notifications.length === 0 ? (
            <div className="empty-state">
              <b>{tr("暂无通知记录。")}</b>
              <p className="muted">{tr("错误、警告与操作结果会归档于此。")}</p>
            </div>
          ) : (
            <ol className="logs-list">
              {notifications.map((notification) => {
                const copyKey = `notification-${notification.id}`;
                const title = notification.title;
                const copyLabel =
                  title !== null && title !== "" ? title : notification.message.slice(0, 40);
                return (
                  <li key={notification.id} className={`logs-row logs-level-${notification.kind}`}>
                    <div className="logs-row-main">
                      <time className="logs-time" dateTime={notification.ts} title={notification.ts}>
                        {formatTimestamp(notification.ts)}
                      </time>
                      <span className={NOTIFICATION_BADGES[notification.kind]}>
                        {NOTIFICATION_LABELS[notification.kind]}
                      </span>
                      <span className="badge neutral" title={SOURCE_HINTS[notification.source]}>
                        {SOURCE_LABELS[notification.source]}
                      </span>
                      {title !== null && title !== "" && (
                        <span className="logs-notification-title" title={title}>
                          {title}
                        </span>
                      )}
                      <span className="logs-message">{notification.message}</span>
                      <span className="logs-row-actions">
                        {copiedKey === copyKey && <span className="logs-copied">{tr("已复制")}</span>}
                        <button
                          type="button"
                          className="btn small ghost"
                          aria-label={tr("复制通知「{0}」", copyLabel)}
                          onClick={() =>
                            void handleCopyText(copyKey, formatNotificationText(notification))
                          }
                        >
                          {tr("复制")}
                        </button>
                      </span>
                    </div>
                    {notification.detail !== null && notification.detail !== "" && (
                      <details className="logs-context">
                        <summary>{tr("详情")}</summary>
                        <pre className="mono">{notification.detail}</pre>
                      </details>
                    )}
                  </li>
                );
              })}
            </ol>
          )
        ) : channel === "player" ? (
          reversedPlayerEvents.length === 0 ? (
            <div className="empty-state">
              <b>{tr("暂无播放器实时事件。")}</b>
              <p className="muted">{tr("开始播放后，播放器事件会显示在这里。")}</p>
            </div>
          ) : (
            <ol className="logs-list">
              {reversedPlayerEvents.map((item) => {
                const rawJson = JSON.stringify(item.event);
                const copyKey = `pev-${item.id}`;
                return (
                  <li key={item.id} className="logs-row logs-level-info">
                    <div className="logs-row-main">
                      <time className="logs-time">{formatTime(item.at)}</time>
                      <span className="badge neutral">{item.event.kind}</span>
                      {item.event.pid !== null && (
                        <span className="logs-target mono">pid:{item.event.pid}</span>
                      )}
                      <span className="logs-message mono">{rawJson}</span>
                      <span className="logs-row-actions">
                        {copiedKey === copyKey && <span className="logs-copied">{tr("已复制")}</span>}
                        <button
                          type="button"
                          className="btn small ghost"
                          onClick={() => void handleCopyText(copyKey, rawJson)}
                        >
                          {tr("复制原文")}
                        </button>
                      </span>
                    </div>
                  </li>
                );
              })}
            </ol>
          )
        ) : visibleEntries.length === 0 ? (
          <div className="empty-state">
            <b>{tr("当前分类暂无匹配日志。")}</b>
            <p className="muted">
              {total === 0
                ? tr("执行探测、播放或部署等操作后，日志会显示在这里。")
                : tr("当前筛选条件下没有匹配记录。")}
            </p>
          </div>
        ) : (
          <ol className="logs-list">
            {visibleEntries.map((entry) => {
              const code = parseErrorCode(entry.message);
              const isDeps = logChannelForTarget(entry.target) === "deps";
              const entryKey = `log-${entry.id}`;
              const codeKey = `code-${entry.id}`;
              return (
                <li key={entry.id} className={`logs-row logs-level-${entry.level}`}>
                  <div className="logs-row-main">
                    <time className="logs-time" dateTime={entry.ts} title={entry.ts}>
                      {formatTimestamp(entry.ts)}
                    </time>
                    <span className={LEVEL_BADGES[entry.level]}>{LEVEL_LABELS[entry.level]}</span>
                    <span className={`badge ${isDeps ? "warn" : "neutral"}`}>
                      {isDeps ? tr("依赖/网络") : tr("应用核心")}
                    </span>
                    <span className="logs-target mono">
                      {entry.target}
                    </span>
                    {code !== null && (
                      <button
                        type="button"
                        className="badge error mono"
                        style={{ cursor: "pointer", border: "none" }}
                        title={tr("点击复制该条错误码与原始消息")}
                        onClick={() => void handleCopyText(codeKey, entry.message)}
                      >
                        [{code}]{copiedKey === codeKey ? tr(" 已复制") : ""}
                      </button>
                    )}
                    <span className="logs-message">{entry.message}</span>
                    <span className="logs-row-actions">
                      {copiedKey === entryKey && <span className="logs-copied">{tr("已复制")}</span>}
                      <button
                        type="button"
                        className="btn small ghost"
                        aria-label={tr("复制第 {0} 条日志原文", entry.id)}
                        onClick={() => void handleCopyText(entryKey, formatEntryText(entry))}
                      >
                        {tr("复制原文")}
                      </button>
                    </span>
                  </div>
                  {entry.context !== undefined && entry.context !== "" && (
                    <details className="logs-context">
                      <summary>{tr("上下文")}</summary>
                      <pre className="mono">{entry.context}</pre>
                    </details>
                  )}
                </li>
              );
            })}
          </ol>
        )}
      </div>
    </div>
  );
}
