/**
 * 主机能力注册表上下文（`host_capabilities`）。
 *
 * 桌面 GUI 与浏览器 WebUI 共用同一套 React 页面：本模块在挂载时读取一次后端能力快照，
 * 页面据此隐藏/禁用当前宿主不可用的入口，而不是等用户点击后才收到 `command_not_allowed`。
 *
 * - 浏览器桥在 `<head>` 注入 `globalThis.__BLUSHIFT_WEBUI__ = true`，首帧即可同步判断；
 * - 快照未返回前使用安全的默认特性开关（WebUI 默认关闭桌面专属能力，保留标题缩略图等只读能力）；
 * - `refresh()` 供保存 `smbBaseUrl` 等设置后重新读取（同一个后端快照同源）。
 */

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { ReactNode } from "react";
import { hostCapabilities as fetchHostCapabilities, toErrorMessage } from "./ipc";
import type {
  CommandAvailabilityDto,
  HostCapabilitiesDto,
  HostFeatureFlagsDto,
} from "./types";

/** WebUI 提示由 `webui/bridge.rs` 在页面脚本之前同步写入。 */
const WEBUI_HINT = Boolean(
  (globalThis as { __BLUSHIFT_WEBUI__?: boolean }).__BLUSHIFT_WEBUI__,
);

const DESKTOP_FEATURES: HostFeatureFlagsDto = {
  playback: true,
  titleThumbnails: true,
  menuCapture: true,
  driveControl: true,
  depsInstall: true,
  nativeDialog: true,
  externalMediaHandoff: true,
  chapterTools: true,
  mkvSplit: true,
  metadataScrape: true,
};

const WEBUI_FEATURES: HostFeatureFlagsDto = {
  playback: false,
  titleThumbnails: true,
  menuCapture: false,
  driveControl: false,
  depsInstall: false,
  nativeDialog: false,
  externalMediaHandoff: true,
  chapterTools: true,
  mkvSplit: true,
  metadataScrape: true,
};

export interface HostCapabilitiesContextValue {
  host: HostCapabilitiesDto["host"];
  /** 当前是否为浏览器 WebUI（同步提示；快照返回后以 `host` 为准）。 */
  isWebUi: boolean;
  features: HostFeatureFlagsDto;
  commands: Record<string, CommandAvailabilityDto>;
  smbBaseUrl: string;
  /** 能力快照是否已返回（false 时使用安全默认值）。 */
  loaded: boolean;
  /** 命令是否可在当前宿主执行（快照返回前 WebUI 一律 false，桌面一律 true）。 */
  can: (commandId: string) => boolean;
  /** 命令不可用原因（中文；可用/未知为 null）。 */
  reason: (commandId: string) => string | null;
  /** 重新读取能力快照（保存设置后调用）。 */
  refresh: () => Promise<void>;
  /** 最近一次读取失败的原因（正常为 null）。 */
  loadError: string | null;
}

const DEFAULT_VALUE: HostCapabilitiesContextValue = {
  host: WEBUI_HINT ? "webui" : "desktop_gui",
  isWebUi: WEBUI_HINT,
  features: WEBUI_HINT ? WEBUI_FEATURES : DESKTOP_FEATURES,
  commands: {},
  smbBaseUrl: "",
  loaded: false,
  can: (commandId: string) => {
    void commandId;
    return !WEBUI_HINT;
  },
  reason: () => null,
  refresh: async () => undefined,
  loadError: null,
};

const HostCapabilitiesContext =
  createContext<HostCapabilitiesContextValue>(DEFAULT_VALUE);

export function HostCapabilitiesProvider({ children }: { children: ReactNode }) {
  const [snapshot, setSnapshot] = useState<HostCapabilitiesDto | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const initialRequestedRef = useRef(false);

  const refresh = useCallback(async () => {
    try {
      const next = await fetchHostCapabilities();
      setSnapshot(next);
      setLoadError(null);
    } catch (error) {
      // 纯浏览器预览/旧后端没有该命令时保持安全默认值，不阻塞页面；错误仅用于诊断。
      setLoadError(toErrorMessage(error));
    }
  }, []);

  useEffect(() => {
    if (initialRequestedRef.current) return;
    initialRequestedRef.current = true;
    void refresh();
  }, [refresh]);

  const value = useMemo<HostCapabilitiesContextValue>(() => {
    const isWebUi = WEBUI_HINT || snapshot?.host === "webui";
    const commands = snapshot?.commands ?? {};
    const features = snapshot?.features ?? (isWebUi ? WEBUI_FEATURES : DESKTOP_FEATURES);
    return {
      host: snapshot?.host ?? (isWebUi ? "webui" : "desktop_gui"),
      isWebUi,
      features,
      commands,
      smbBaseUrl: snapshot?.smbBaseUrl ?? "",
      loaded: snapshot !== null,
      can: (commandId: string) => {
        if (snapshot === null) return !isWebUi;
        return commands[commandId]?.available === true;
      },
      reason: (commandId: string) => commands[commandId]?.unavailableReason ?? null,
      refresh,
      loadError,
    };
  }, [loadError, refresh, snapshot]);

  return (
    <HostCapabilitiesContext.Provider value={value}>
      {children}
    </HostCapabilitiesContext.Provider>
  );
}

export function useHostCapabilities(): HostCapabilitiesContextValue {
  return useContext(HostCapabilitiesContext);
}
