import { tr } from "../i18n/text.ts";
import { useEffect, useState, useSyncExternalStore } from "react";
import { useDepsProgress } from "../hooks/useDepsProgress";
import { isCancelledInstallError } from "../lib/deps";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  chapterSetToolDirectory, chapterToolStatus, depsCancelInstall, depsInstall, depsStatus,
  dialogPickFolder, toErrorMessage,
} from "../lib/ipc";
import type { ChapterToolStatusDto, DepsComponentDto } from "../lib/types";

const id = "mkvtoolnix";
const desktop = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

// 已打开的抓取结果、拆集草稿与运行环境会同时挂载，共用一次检测和一次安装。
interface ToolState {
  toolStatus: ChapterToolStatusDto | null;
  toolStatusError: string | null;
  action: "check" | "pick" | "install" | "reset" | null;
  actionError: string | null;
  installations: number;
}
let state: ToolState = { toolStatus: null, toolStatusError: null, action: null, actionError: null, installations: 0 };
const listeners = new Set<() => void>();
function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}
function snapshot() { return state; }
function update(patch: Partial<ToolState>) {
  state = { ...state, ...patch };
  listeners.forEach((listener) => listener());
}

async function run(action: NonNullable<ToolState["action"]>) {
  if (!desktop || state.action) return;
  update({ action, actionError: null });
  try {
    let toolStatus: ChapterToolStatusDto;
    if (action === "pick" || action === "reset") {
      const path = action === "reset" ? null : await dialogPickFolder({
        title: tr("选择包含 mkvmerge 和 mkvpropedit 的文件夹"),
        defaultPath: state.toolStatus?.configuredDirectory ?? null,
      });
      if (!path && action === "pick") return;
      toolStatus = await chapterSetToolDirectory(path);
    } else {
      if (action === "install") {
        await depsInstall(id);
        update({ installations: state.installations + 1 });
      }
      toolStatus = await chapterToolStatus();
    }
    update({ toolStatus, toolStatusError: null });
    if (action === "install" && (!toolStatus.available || !toolStatus.mkvmergeAvailable)) {
      update({ actionError: tr("已安装，但仍缺少工具。请在运行环境中检查当前路径。") });
    }
  } catch (error) {
    const message = toErrorMessage(error);
    if (action === "check") update({ toolStatusError: message });
    else update({ actionError: isCancelledInstallError(message) ? null : message });
  } finally {
    update({ action: null });
  }
}

export function refreshToolStatus() { return run("check"); }

export function useMkvTools() {
  const current = useSyncExternalStore(subscribe, snapshot);
  useEffect(() => { void refreshToolStatus(); }, []);
  return { ...current, toolStatusBusy: current.action !== null };
}

export function MkvToolSetup({ component, disabled = false }: {
  component?: DepsComponentDto | null;
  disabled?: boolean;
}) {
  const { features } = useHostCapabilities();
  const { toolStatus, action, actionError } = useSyncExternalStore(subscribe, snapshot);
  const { progress } = useDepsProgress();
  const [spec, setSpec] = useState<DepsComponentDto | null>(null);
  const [error, setError] = useState<string | null>(null);
  const supported = desktop && features.depsInstall;
  const ready = toolStatus?.available && toolStatus.mkvmergeAvailable;
  const busy = disabled || action !== null;
  useEffect(() => {
    if (!supported || component !== undefined || ready || action !== null) return;
    let stale = false;
    void depsStatus().then((status) => {
      if (stale) return;
      setSpec(status.components.find((item) => item.id === id) ?? null);
      setError(null);
    }).catch((reason) => { if (!stale) setError(toErrorMessage(reason)); });
    return () => { stale = true; };
  }, [supported, component, ready, action]);

  if (!supported) return null;
  const pkg = component ?? spec;
  const repair = pkg?.healthy === false || toolStatus?.message?.includes("[MKVTOOLNIX_DAMAGED]");
  const size = pkg?.sizeBytes ? " · " + Math.ceil(pkg.sizeBytes / 1048576) + " MiB" : "";
  return (
    <div className="mkv-tool-setup">
      {(!ready || repair) && pkg?.installable && action !== "install" && (
        <button type="button" className="btn small primary" disabled={busy}
          title={[tr("安装到 Blushift 运行环境"), pkg.version, pkg.license, pkg.sha256].filter(Boolean).join(" · ")}
          onClick={() => void run("install")}>
          {repair ? tr("修复") : tr("安装")} MKVToolNix{size}
        </button>
      )}
      {action === "install" ? (
        <>
          <span role="status">{progress[id]?.message || tr("正在准备 MKVToolNix…")}</span>
          <button type="button" className="btn small ghost"
            onClick={() => void depsCancelInstall(id).catch((e) => update({ actionError: toErrorMessage(e) }))}>
            {tr("取消安装")}
          </button>
        </>
      ) : (
        <>
          <button type="button" className="btn small" disabled={busy} onClick={() => void run("pick")}>
            {tr("选择已有目录…")}
          </button>
          {toolStatus?.configuredDirectory && (
            <button type="button" className="btn small ghost" title={toolStatus.configuredDirectory}
              disabled={busy} onClick={() => void run("reset")}>{tr("恢复自动查找")}</button>
          )}
          <button type="button" className="btn small ghost" disabled={busy}
            onClick={() => void refreshToolStatus()}>{tr("重新检测")}</button>
        </>
      )}
      {repair && <span className="hint-line">{tr("托管文件缺失或校验失败。")}</span>}
      {!ready && pkg === null && component === null && !busy &&
        <span className="muted">{tr("此平台没有托管包，可选择现有工具或使用系统安装。")}</span>}
      {(actionError || error) && <span className="hint-line" role="alert">{actionError || error}</span>}
    </div>
  );
}
