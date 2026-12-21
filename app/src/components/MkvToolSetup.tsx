import { tr } from "../i18n/text.ts";
import { useEffect, useState, useSyncExternalStore } from "react";
import { useDepsProgress } from "../hooks/useDepsProgress";
import { depsErrorCode, describeDepsError, isCancelledInstallError, PROGRESS_PHASE_LABELS } from "../lib/deps";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { MKV_SERVER_TOOL_HINTS, missingMkvTools, supportsFlacPackage, type MkvToolPurpose } from "../lib/mkvTools";
import {
  appInfo, chapterSetToolDirectory, chapterToolStatus, depsCancelInstall, depsInstall, depsStatus,
  dialogPickFolder, toErrorMessage,
} from "../lib/ipc";
import type { ChapterToolStatusDto, DepsComponentDto } from "../lib/types";

const hasIpc = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
type InstallId = "mkvtoolnix" | "flac";

// 已打开的抓取结果、拆集草稿与运行环境会同时挂载，共用一次检测和一次安装。
interface ToolState {
  toolStatus: ChapterToolStatusDto | null;
  toolStatusError: string | null;
  action: "check" | "pick" | "reset" | InstallId | null;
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

async function run(
  action: NonNullable<ToolState["action"]>,
  purpose: MkvToolPurpose = "chapters",
  suggestedDirectory?: string | null,
) {
  if (!hasIpc || state.action) return;
  const before = missingMkvTools(state.toolStatus, purpose);
  update({ action, actionError: null });
  try {
    let toolStatus: ChapterToolStatusDto;
    if (action === "pick" || action === "reset") {
      const path = action === "reset" ? null : await dialogPickFolder({
        title: before.needExtract ? tr("选择包含 mkvmerge、mkvpropedit 和 mkvextract 的目录") : tr("选择 MKVToolNix 工具目录"),
        defaultPath: suggestedDirectory ?? state.toolStatus?.configuredDirectory ?? null,
      });
      if (!path && action === "pick") return;
      toolStatus = await chapterSetToolDirectory(path);
    } else {
      if (action === "mkvtoolnix" || action === "flac") {
        await depsInstall(action);
        update({ installations: state.installations + 1 });
      }
      toolStatus = await chapterToolStatus();
    }
    update({ toolStatus, toolStatusError: null });
    const after = missingMkvTools(toolStatus, purpose);
    if ((action === "flac" && after.needFlac) ||
        (action === "mkvtoolnix" && (after.needMerge || after.needPropedit || (before.needExtract && after.needExtract)))) {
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
  // 仅安装独立编码器时，已有的 mkvmerge 和 mkvpropedit 仍可使用。
  return { ...current, toolStatusBusy: current.action !== null && current.action !== "flac" };
}

export function MkvToolSetup({ components, flacPackage, purpose = "chapters", disabled = false }: {
  components?: readonly DepsComponentDto[] | null;
  flacPackage?: boolean;
  purpose?: MkvToolPurpose;
  disabled?: boolean;
}) {
  const { features, isWebUi, can } = useHostCapabilities();
  const { toolStatus, toolStatusError, action, actionError } = useSyncExternalStore(subscribe, snapshot);
  const { progress } = useDepsProgress();
  const [specs, setSpecs] = useState<DepsComponentDto[] | null>(null);
  const [detectedSupport, setDetectedSupport] = useState<boolean | null>(null);
  const supportsFlac = flacPackage ?? detectedSupport;
  const [error, setError] = useState<string | null>(null);
  const canInstall = hasIpc && !isWebUi && features.depsInstall && can("deps_install");
  const canPick = hasIpc && !isWebUi && features.nativeDialog && can("chapter_set_tool_directory") && can("dialog_pick_folder");
  const { needMkv, needMerge, needPropedit, needExtract, needFlac } = missingMkvTools(toolStatus, purpose);
  const busy = disabled || action !== null;
  useEffect(() => {
    if (!canInstall || components !== undefined || action !== null) return;
    let stale = false;
    void depsStatus().then((status) => {
      if (stale) return;
      setSpecs(status.components);
      setError(null);
    }).catch((reason) => { if (!stale) setError(toErrorMessage(reason)); });
    return () => { stale = true; };
  }, [canInstall, components, action]);

  // 运行环境已有平台信息。独立拆分卡仅在用户展开缺失提示时查询。
  useEffect(() => {
    if (!canInstall || !needFlac || supportsFlac !== null) return;
    let stale = false;
    void appInfo().then((info) => {
      if (!stale) setDetectedSupport(supportsFlacPackage(info.platform));
    }).catch(() => { if (!stale) setDetectedSupport(false); });
    return () => { stale = true; };
  }, [canInstall, needFlac, supportsFlac]);

  const packages = components === undefined ? specs : components;
  const mkv = packages?.find((item) => item.id === "mkvtoolnix");
  const flac = packages?.find((item) => item.id === "flac");
  const damagedMkv = mkv?.healthy === false || toolStatus?.message?.includes("[MKVTOOLNIX_DAMAGED]");
  const damagedFlac = needFlac && supportsFlac && flac?.healthy === false;
  // 指定目录和 PATH 优先于托管目录。此时重复安装不会改变正在使用的 mkvmerge。
  const overrideMerge = needExtract && toolStatus?.mkvmergeSource === "env_override";
  const suggestedDirectory = needExtract && mkv?.healthy && !damagedMkv ? mkv.installedPath : null;
  const installing = action === "mkvtoolnix" || action === "flac" ? action : null;
  const installButton = (id: InstallId, pkg: DepsComponentDto, repair: boolean) => {
    const size = pkg.sizeBytes ? " · " + Math.ceil(pkg.sizeBytes / 1048576) + " MiB" : "";
    const primary = id === "mkvtoolnix" || !needMkv;
    return (
      <button type="button" className={primary ? "btn small primary" : "btn small"} disabled={busy}
        title={[tr("安装到 Blushift 运行环境"), pkg.version, pkg.license, pkg.sha256].filter(Boolean).join(" · ")}
        onClick={() => void run(id, purpose)}>
        {repair ? tr("修复") : tr("安装")} {id === "flac" ? "flac" : "MKVToolNix"}{size}
      </button>
    );
  };
  const recheck = <button type="button" className="btn small ghost" disabled={busy}
    onClick={() => void refreshToolStatus()}>{tr("重新检测")}</button>;
  if (isWebUi) {
    if (!needMkv && !needFlac && !toolStatusError) return null;
    return (
      <div className="mkv-tool-setup">
        {needMkv && damagedMkv ? <span>{MKV_SERVER_TOOL_HINTS.MKVTOOLNIX_DAMAGED}</span>
          : needExtract ? <span>{MKV_SERVER_TOOL_HINTS.MKVEXTRACT_NOT_FOUND}</span>
          : needMerge ? <span>{MKV_SERVER_TOOL_HINTS.MKVMERGE_NOT_FOUND}</span>
          : needPropedit && <span>{MKV_SERVER_TOOL_HINTS.MKVPROPEDIT_NOT_FOUND}</span>}
        {needFlac && <span>{MKV_SERVER_TOOL_HINTS.FLAC_NOT_FOUND}</span>}
        {can("chapter_tool_status") && recheck}
      </div>
    );
  }
  if (!hasIpc) return null;
  const event = installing ? progress[installing] : undefined;
  const showDirectory = purpose !== "split" || (!overrideMerge && needMkv) || !!toolStatusError;
  const rawError = actionError || error;
  const errorHint = rawError && (depsErrorCode(rawError) === "MKVTOOLNIX_DIRECTORY_INVALID"
    ? tr("目录无效。请选择包含 mkvmerge 和 mkvpropedit 的本地 MKVToolNix 目录。")
    : describeDepsError(rawError));
  return (
    <div className="mkv-tool-setup">
      {installing ? (
        <>
          <span role="status">
            {installing === "flac" ? "flac" : "MKVToolNix"} · {event ? PROGRESS_PHASE_LABELS[event.phase] : tr("准备安装")}
            {event?.percent != null && ` · ${event.percent}%`}
          </span>
          {can("deps_cancel_install") && <button type="button" className="btn small ghost"
            onClick={() => void depsCancelInstall(installing).catch((e) => update({ actionError: toErrorMessage(e) }))}>
            {tr("取消安装")}
          </button>}
        </>
      ) : (
        <>
          {canInstall && mkv?.installable && (damagedMkv || needPropedit || needMerge ||
              (needExtract && !suggestedDirectory && !overrideMerge)) &&
            installButton("mkvtoolnix", mkv, !!damagedMkv || (needExtract && mkv.state === "installed"))}
          {needFlac && canInstall && supportsFlac && flac?.installable &&
            installButton("flac", flac, flac.healthy === false || flac.state === "installed")}
          {canPick && showDirectory && <button type="button" className="btn small" disabled={busy}
            onClick={() => void run("pick", purpose, suggestedDirectory)}>
            {tr("选择已有目录…")}
          </button>}
          {canPick && showDirectory && toolStatus?.configuredDirectory && (
            <button type="button" className="btn small ghost" title={toolStatus.configuredDirectory}
              disabled={busy} onClick={() => void run("reset")}>{tr("恢复自动查找")}</button>
          )}
          {recheck}
        </>
      )}
      {(damagedMkv || damagedFlac) && <span className="hint-line">{tr("托管文件缺失或校验失败。")}</span>}
      {needExtract && <span className="muted">
        {overrideMerge ? tr("环境变量指定了 mkvmerge。请在该目录安装 mkvextract，或更改环境变量后重启。")
          : suggestedDirectory && canPick ? tr("当前使用的目录缺少 mkvextract。请选择已安装的完整 MKVToolNix 目录。")
          : tr("请确保 mkvextract 与 mkvmerge 在同一目录。")}
      </span>}
      {needMkv && packages && !mkv?.installable && !busy &&
        <span className="muted">{tr("此平台没有托管包，可选择现有工具或使用系统安装。")}</span>}
      {needFlac && (!canInstall || supportsFlac === false || (packages && !flac?.installable) || error) &&
        <span className="muted">{tr("请在系统中安装 flac 并将其加入 PATH。")}</span>}
      {rawError && <span className="hint-line" role="alert" title={errorHint ? rawError : undefined}>{errorHint || rawError}</span>}
    </div>
  );
}
