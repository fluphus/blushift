import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { copyText } from "../lib/clipboard";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  toErrorMessage,
  webuiOpenPanel,
  webuiSettingsGet,
  webuiSettingsSet,
  webuiStart,
  webuiStatus,
  webuiStop,
} from "../lib/ipc";
import type { WebUiBindMode, WebUiSettingsDto, WebUiStatusDto } from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";

const DEFAULT_PORT = 17890;
const MIN_PORT = 1024;
const MAX_PORT = 65535;

interface BindModeOption {
  value: WebUiBindMode;
  label: string;
  hint: string;
}

/** 绑定范围选项（顺序与后端 `BindMode` 一致；全部仍要求 Bearer token）。 */
const BIND_MODES: readonly BindModeOption[] = [
  {
    value: "local",
    get label() { return tr("仅本机（127.0.0.1）"); },
    get hint() { return tr("只监听回环地址，其它设备无法连接。"); },
  },
  {
    value: "lan",
    get label() { return tr("局域网（0.0.0.0）"); },
    get hint() { return tr("同网段设备可访问，仍需输入访问令牌。"); },
  },
  {
    value: "public",
    get label() { return tr("公网（0.0.0.0，需反代）"); },
    get hint() { return tr("裸 HTTP 暴露公网不安全，需配合 HTTPS 反代或加密隧道。"); },
  },
];

const PUBLIC_WARNING =
  "公网裸 HTTP 会明文传输访问令牌，请仅配合 HTTPS 反代或加密隧道使用。";

const LAN_WARNING =
  "同网段设备凭访问令牌即可控制抓取任务，仅建议在可信局域网开启。";

type BusyKind = "load" | "save" | "start" | "stop" | "open" | "status" | null;

interface FormState {
  enabled: boolean;
  bindMode: WebUiBindMode;
  portText: string;
  smbBaseUrl: string;
}

function formFromSettings(settings: WebUiSettingsDto): FormState {
  return {
    enabled: settings.enabled,
    bindMode: settings.bindMode,
    portText: String(settings.port),
    smbBaseUrl: settings.smbBaseUrl ?? "",
  };
}

const EMPTY_FORM: FormState = {
  enabled: true,
  bindMode: "local",
  portText: String(DEFAULT_PORT),
  smbBaseUrl: "",
};

type ParsedPort = { ok: true; port: number } | { ok: false; message: string };

/** 客户端端口校验（后端仍以 `[WEBUI_INVALID]` 最终把关）。 */
function parsePort(text: string): ParsedPort {
  const trimmed = text.trim();
  if (!/^\d+$/.test(trimmed)) {
    return { ok: false, message: tr("端口必须是整数（1024–65535）") };
  }
  const port = Number(trimmed);
  if (!Number.isInteger(port) || port < MIN_PORT || port > MAX_PORT) {
    return { ok: false, message: tr("端口需在 {0}–{1} 之间", MIN_PORT, MAX_PORT) };
  }
  return { ok: true, port };
}

function modeOption(mode: WebUiBindMode): BindModeOption {
  return BIND_MODES.find((option) => option.value === mode) ?? BIND_MODES[0];
}

function uniqueUrls(urls: readonly (string | null | undefined)[]): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const url of urls) {
    if (url === null || url === undefined || url === "" || seen.has(url)) continue;
    seen.add(url);
    result.push(url);
  }
  return result;
}

function CopyUrlButton({ url, label }: { url: string; label: string }) {
  const toast = useToast();
  return (
    <button
      type="button"
      className="btn small ghost"
      title={tr("复制{0}：{1}", label, url)}
      onClick={() => {
        void copyText(url).then((ok) => {
          toast.push({
            source: "user",
            kind: ok ? "success" : "warn",
            title: ok ? tr("已复制{0}", label) : tr("复制失败"),
            message: ok ? url : tr("剪贴板不可用，请手动选中文本复制。"),
            autoDismissMs: 4000,
          });
        });
      }}
    >
      {tr("复制")}
    </button>
  );
}

/**
 * W1：WebUI 控制台（本机 / 局域网 / 公网）设置卡。
 *
 * 产品边界（与后端 `webui` 模块一致）：
 * - 浏览器里运行应用自己的 React 前端（同一套页面/布局/文案），不是另一套只读面板；
 * - 命令白名单：只读（光驱/盘片、任务状态、档案、Headless 设置/状态、日志、运行环境）+ 写
 *   （抓取 BD/DVD/CD、整盘备份、档案编辑/封面、Headless 设置/实跑/取消，均需 Bearer token
 *   与 `X-Blushift-Confirm`，高风险操作在页面内 `confirm`）；
 * - **不开放** raw / firmware / NV / 驱动模式 / UAC helper / 依赖安装 / 远程播放 / 任意文件
 *   读写 / 删除等桌面能力；
 * - 所有 API 都需要 `Authorization: Bearer <token>`，不存在“无 token 的 LAN 模式”；
 * - `local` 只绑 127.0.0.1；`lan` 绑 0.0.0.0（同网段可访问）；`public` 同样绑 0.0.0.0 但明确
 *   警告裸 HTTP 公网不安全（建议 HTTPS 反代/防火墙/WireGuard）；三者都不开放 CORS 通配；
 * - 进度不靠推送：浏览器桥轮询 `/api/v1/events`，抓取/备份/CD/Headless 等进度与终态实时刷新；
 * - token 只在本机设置卡中展示并可复制，页面存 `sessionStorage`。
 *
 * 本卡片不自动启动服务（除非用户在设置里开启“随应用启动”并保存）；操作按钮全部显式触发。
 * 保存绑定模式/端口时若服务正在运行，后端会自动按新设置重启监听。
 */
export function WebUiSettingsCard() {
  const toast = useToast();
  const { isWebUi, smbBaseUrl: hostSmbBaseUrl, refresh: refreshCapabilities } =
    useHostCapabilities();
  const mountedRef = useRef(true);
  const [settings, setSettings] = useState<WebUiSettingsDto | null>(null);
  const [status, setStatus] = useState<WebUiStatusDto | null>(null);
  const [form, setForm] = useState<FormState>(EMPTY_FORM);
  const [error, setError] = useState<string | null>(null);
  const [showToken, setShowToken] = useState(false);
  const [busy, setBusy] = useState<BusyKind>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const applySettings = useCallback((next: WebUiSettingsDto) => {
    setSettings(next);
    setForm(formFromSettings(next));
  }, []);

  const refreshStatus = useCallback(async () => {
    const next = await webuiStatus();
    if (!mountedRef.current) return;
    setStatus(next);
  }, []);

  const load = useCallback(async () => {
    // WebUI 里服务开关/端口读取命令不对浏览器开放：保留能力快照中的只读信息。
    if (isWebUi) return;
    setBusy("load");
    setError(null);
    try {
      const next = await webuiSettingsGet();
      if (!mountedRef.current) return;
      applySettings(next);
      setStatus(null);
      await refreshStatus().catch(() => undefined);
    } catch (loadError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(loadError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [applySettings, isWebUi, refreshStatus]);

  useEffect(() => {
    if (isWebUi) return;
    void load();
  }, [isWebUi, load]);

  const update = useCallback((patch: Partial<FormState>) => {
    setForm((current) => ({ ...current, ...patch }));
  }, []);

  const busyAny = busy !== null;

  /** 把表单保存到后端（启动/停止前也先保存，避免“启动用的是旧端口”）。 */
  const persistForm = useCallback(async (): Promise<WebUiSettingsDto | null> => {
    const parsed = parsePort(form.portText);
    if (!parsed.ok) {
      setError(`[WEBUI_INVALID] ${parsed.message}`);
      return null;
    }
    const saved = await webuiSettingsSet({
      enabled: form.enabled,
      bindMode: form.bindMode,
      port: parsed.port,
      smbBaseUrl: form.smbBaseUrl.trim(),
    });
    if (mountedRef.current) applySettings(saved);
    // 保存 SMB 前缀后刷新能力快照，外部播放器动作立即使用新值（无需刷新页面）。
    void refreshCapabilities();
    return saved;
  }, [form, applySettings, refreshCapabilities]);

  const save = useCallback(async () => {
    setBusy("save");
    setError(null);
    try {
      const saved = await persistForm();
      if (saved === null || !mountedRef.current) return;
      await refreshStatus().catch(() => undefined);
      toast.push({
        source: "user",
        kind: saved.lastError === null ? "success" : "warn",
        title: tr("WebUI 设置已保存"),
        message:
          saved.bindMode === "local"
            ? tr("已保存：仅本机访问。")
            : saved.bindMode === "lan"
              ? tr("已保存：同网段可访问，仍需访问令牌。")
              : tr("已保存：公网模式；请确保已配置 HTTPS 反代或隧道。"),
        detail: saved.warning ?? undefined,
      });
      if (saved.lastError !== null) setError(saved.lastError);
    } catch (saveError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(saveError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [persistForm, refreshStatus, toast]);

  const start = useCallback(async () => {
    setBusy("start");
    setError(null);
    try {
      const saved = await persistForm();
      if (saved === null || !mountedRef.current) return;
      const next = await webuiStart();
      if (!mountedRef.current) return;
      setStatus(next);
      const refreshed = await webuiSettingsGet();
      if (mountedRef.current) applySettings(refreshed);
      toast.push({
        source: "user",
        kind: next.bindMode === "public" ? "warn" : "success",
        title: tr("WebUI 控制台已启动"),
        message:
          next.bindMode === "public"
            ? tr("监听 {0}:{1}；请配合 HTTPS 反代或加密隧道。", next.bindAddress, next.port)
            : next.bindMode === "lan"
              ? tr("监听 {0}:{1}：同网段可访问（需访问令牌）。", next.bindAddress, next.port)
              : tr("已监听 127.0.0.1:{0}（仅本机）。", next.port),
        detail: next.url ?? undefined,
      });
    } catch (startError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(startError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [persistForm, applySettings, toast]);

  const stop = useCallback(async () => {
    setBusy("stop");
    setError(null);
    try {
      const next = await webuiStop();
      if (!mountedRef.current) return;
      setStatus(next);
      const refreshed = await webuiSettingsGet();
      if (mountedRef.current) applySettings(refreshed);
      toast.push({
        source: "user",
        kind: "info",
        title: tr("WebUI 控制台已停止"),
        message: tr("监听已关闭，已保存设置不受影响。"),
      });
    } catch (stopError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(stopError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [applySettings, toast]);

  const open = useCallback(async () => {
    setBusy("open");
    setError(null);
    try {
      const result = await webuiOpenPanel();
      if (!mountedRef.current) return;
      toast.push({
        source: "user",
        kind: "success",
        title: tr("已用系统浏览器打开 WebUI 控制台"),
        message: result.message,
        detail: tr("地址：{0}", result.url),
      });
    } catch (openError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(openError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [toast]);

  const refresh = useCallback(async () => {
    setBusy("status");
    setError(null);
    try {
      await refreshStatus();
    } catch (statusError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(statusError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [refreshStatus]);

  const running = status?.running ?? settings?.running ?? false;
  const activeMode: WebUiBindMode =
    status?.bindMode ?? settings?.bindMode ?? form.bindMode;
  const activePort = status?.port ?? settings?.port ?? DEFAULT_PORT;
  const urls = uniqueUrls([
    status?.url,
    ...(status?.lanUrls ?? []),
    settings?.url,
    ...(settings?.lanUrls ?? []),
  ]);
  const localUrl = status?.localUrl ?? settings?.localUrl ?? null;
  const exposureWarning =
    status?.exposureWarning ??
    (running && activeMode === "public"
      ? tr(PUBLIC_WARNING)
      : running && activeMode === "lan"
        ? tr(LAN_WARNING)
        : null);
  const selectedOption = modeOption(form.bindMode);

  return (
    <section className="card webui-card" aria-label={tr("WebUI / NAS 控制台设置")}>
      <div className="card-head">
        <h2 className="card-title">{tr("WebUI / NAS 控制台")}</h2>
        <div className="card-head-actions">
          <span className={isWebUi ? "badge neutral" : running ? "badge ok" : "badge neutral"}>
            {isWebUi ? tr("浏览器端") : running ? tr("运行中") : tr("未启动")}
          </span>
          {!isWebUi && running && (
            <span className="card-meta mono">
              {status?.bindAddress ?? (activeMode === "local" ? "127.0.0.1" : "0.0.0.0")}:
              {activePort}
            </span>
          )}
          {!isWebUi && (
            <button
              type="button"
              className="btn small ghost"
              onClick={() => void refresh()}
              disabled={busyAny}
              title={tr("刷新当前状态")}
            >
              {busy === "status" ? tr("刷新中…") : tr("刷新状态")}
            </button>
          )}
        </div>
      </div>

      <p className="mkv-card-desc">
        {isWebUi
          ? tr("默认仅监听本机 127.0.0.1，局域网访问需在桌面端开启。浏览器端可直接抓取、备份，并用外部播放器无损播放。")
          : tr("默认仅监听本机 127.0.0.1 并随应用启动；局域网访问需手动切换，所有请求均需访问令牌。")}
      </p>

      {isWebUi && (
        <>
          <div className="capability-note">{tr("WebUI 服务开关与端口请在桌面端修改")}</div>
          <div className="cd-path-line" style={{ marginTop: 8 }}>
            <span className="muted">{tr("SMB 共享前缀：")}</span>
            <span className="mono">
              {hostSmbBaseUrl.trim() !== "" ? hostSmbBaseUrl : tr("未配置（仍可用 .m3u 无损直连）")}
            </span>
          </div>
        </>
      )}

      {exposureWarning !== null && (
        <div className="hint-line webui-exposure" role="alert">
          {exposureWarning}
        </div>
      )}

      {settings !== null && settings.warning !== null && (
        <div className="hint-line" role="status">
          {tr("设置警告 · {0}", settings.warning)}
        </div>
      )}

      {settings !== null && settings.lastError !== null && (
        <ErrorNote
          title={tr("WebUI 启动失败")}
          message={settings.lastError}
          hint={tr("端口可能被占用或被防火墙拦截。")}
        />
      )}

      {error !== null && (
        <ErrorNote
          title={tr("WebUI 操作失败")}
          message={error}
          hint={tr("端口被占用或安全软件拦截时可能启动失败。")}
          onDismiss={() => setError(null)}
        />
      )}

      {!isWebUi && (
      <div className="mkv-form-grid">
        <label className="cd-field mkv-check-row" htmlFor="webui-enabled">
          <span className="cd-field-label">{tr("随应用启动")}</span>
          <span className="mkv-inline-row">
            <input
              id="webui-enabled"
              type="checkbox"
              checked={form.enabled}
              disabled={busyAny}
              onChange={(event) => update({ enabled: event.target.checked })}
            />
          </span>
        </label>

        <label className="cd-field" htmlFor="webui-bind-mode">
          <span className="cd-field-label">{tr("绑定范围")}</span>
          <select
            id="webui-bind-mode"
            className="cd-input webui-select"
            value={form.bindMode}
            disabled={busyAny}
            onChange={(event) =>
              update({ bindMode: event.target.value as WebUiBindMode })
            }
          >
            {BIND_MODES.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
          <p className="mkv-card-note">{selectedOption.hint}</p>
          {form.bindMode === "public" && (
            <p className="webui-public-warning" role="alert">
              {tr(PUBLIC_WARNING)}
            </p>
          )}
          {form.bindMode === "lan" && (
            <p className="webui-lan-note" role="status">
              {tr(LAN_WARNING)}
            </p>
          )}
        </label>

        <label className="cd-field" htmlFor="webui-port">
          <span className="cd-field-label">
            {tr("端口（{0}–{1}，默认 {2}）", MIN_PORT, MAX_PORT, DEFAULT_PORT)}</span>
          <input
            id="webui-port"
            type="number"
            min={MIN_PORT}
            max={MAX_PORT}
            step={1}
            className="cd-input webui-port"
            value={form.portText}
            disabled={busyAny}
            onChange={(event) => update({ portText: event.target.value })}
          />
          <p className="mkv-card-note">{tr("保存后若服务运行中，会按新设置重启监听。")}</p>
        </label>

        <label className="cd-field mkv-field-wide" htmlFor="webui-smb-base">
          <span className="cd-field-label">{tr("SMB 共享前缀（可选）")}</span>
          <input
            id="webui-smb-base"
            type="text"
            className="cd-input mono"
            value={form.smbBaseUrl}
            disabled={busyAny}
            spellCheck={false}
            autoComplete="off"
            placeholder={tr("smb://nas.local/rips 或 \\\\NAS\\rips")}
            onChange={(event) => update({ smbBaseUrl: event.target.value })}
          />
          <p className="mkv-card-note">
            {tr("用于远程端一键复制 SMB 路径给本地 mpv / Infuse / PotPlayer 播放；留空仍可用 .m3u 无损直连。")}
          </p>
        </label>

        <div className="cd-field mkv-field-wide">
          <label className="cd-field-label" htmlFor="webui-token">
            {tr("访问令牌（仅在本页显示，用于浏览器端登录）")}
          </label>
          <div className="mkv-inline-row">
            <input
              id="webui-token"
              type={showToken ? "text" : "password"}
              className="cd-input mono webui-token"
              readOnly
              spellCheck={false}
              autoComplete="off"
              value={settings?.token ?? ""}
              placeholder={tr("读取中…")}
            />
            <button
              type="button"
              className="btn small ghost"
              onClick={() => setShowToken((current) => !current)}
              disabled={settings === null}
            >
              {showToken ? tr("隐藏") : tr("显示")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={settings === null}
              title={tr("复制访问令牌")}
              onClick={() => {
                const token = settings?.token ?? "";
                void copyText(token).then((ok) => {
                  toast.push({
                    source: "user",
                    kind: ok ? "success" : "warn",
                    title: ok ? tr("访问令牌已复制") : tr("复制访问令牌失败"),
                    message: ok
                      ? tr("在浏览器页面中粘贴即可（令牌不会写入 URL 或日志）。")
                      : tr("剪贴板不可用，请点击「显示」后手动选中复制。"),
                    autoDismissMs: 5000,
                  });
                });
              }}
            >
              {tr("复制令牌")}
            </button>
          </div>
          <p className="mkv-card-note">
            {tr("页面只把它保存在")} <code>sessionStorage</code>{tr("，关闭标签页即清除；设置文件损坏时会保留原文件，请修复后再保存。")}
          </p>
        </div>
      </div>
      )}

      {!isWebUi && (
      <div className="mkv-inline-row webui-actions">
        <button
          type="button"
          className="btn small primary"
          onClick={() => void save()}
          disabled={busyAny}
          title={tr("保存绑定范围与端口")}
        >
          {busy === "save" ? tr("保存中…") : tr("保存设置")}
        </button>
        <button
          type="button"
          className="btn"
          onClick={() => void start()}
          disabled={busyAny || running}
          title={tr("保存当前表单并启动服务")}
        >
          {busy === "start" ? tr("启动中…") : tr("启动控制台")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void stop()}
          disabled={busyAny || !running}
          title={tr("停止监听")}
        >
          {busy === "stop" ? tr("停止中…") : tr("停止控制台")}
        </button>
        <button
          type="button"
          className="btn"
          onClick={() => void open()}
          disabled={busyAny || !running}
          title={tr("用默认浏览器打开控制台")}
        >
          {busy === "open" ? tr("打开中…") : tr("打开浏览器")}
        </button>
      </div>
      )}

      {!isWebUi && running && (
        <div className="webui-status" aria-label={tr("WebUI 运行状态")}>
          <div className="webui-status-row">
            <span className="badge ok">{tr("运行中")}</span>
            <span className="muted">{tr("绑定：")}</span>
            <span className="mono">
              {activeMode === "local"
                ? tr("仅本机 127.0.0.1")
                : activeMode === "lan"
                  ? tr("局域网 0.0.0.0（同网段可访问）")
                  : tr("公网 0.0.0.0（实验 / 需反代）")}
            </span>
            <span className="muted">{tr("端口：")}</span>
            <span className="mono">{activePort}</span>
            <span className="badge neutral">{tr("受控写入")}</span>
          </div>
          <div className="webui-status-row">
            <span className="muted">{tr("主访问地址：")}</span>
            <span className="mono webui-url">{urls[0] ?? "—"}</span>
            {urls[0] !== undefined && <CopyUrlButton url={urls[0]} label={tr("主访问地址")} />}
          </div>
          {urls.length > 1 && (
            <div className="webui-status-row">
              <span className="muted">{tr("其它可用地址：")}</span>
              <span className="webui-url-list">
                {urls.slice(1).map((url) => (
                  <span key={url} className="webui-url-item">
                    <span className="mono webui-url">{url}</span>
                    <CopyUrlButton url={url} label={tr("访问地址")} />
                  </span>
                ))}
              </span>
            </div>
          )}
          {localUrl !== null && (
            <div className="webui-status-row">
              <span className="muted">{tr("本机回环：")}</span>
              <span className="mono webui-url">{localUrl}</span>
              <CopyUrlButton url={localUrl} label={tr("本机回环地址")} />
            </div>
          )}
          {activeMode !== "local" && (status?.lanUrls ?? []).length === 0 && (
            <div className="webui-status-row muted">
              {tr("未探测到局域网 IPv4 地址；可用")} <code>{tr("http://<本机IP>:{0}/", activePort)}</code> {tr("手动访问。")}
            </div>
          )}
        </div>
      )}

      {settings !== null && (
        <div className="mkv-settings-path">
          <span className="muted">{tr("配置文件：")}</span>
          <span className="mono">{settings.settingsPath}</span>
          <CopyUrlButton url={settings.settingsPath} label={tr("设置文件路径")} />
        </div>
      )}
    </section>
  );
}
