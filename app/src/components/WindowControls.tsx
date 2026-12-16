import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

/**
 * 无边框窗口（`decorations: false`）的自绘标题栏按钮。
 *
 * - 运行时判定使用 Tauri 官方 `isTauri()`（读取 Tauri 初始化脚本写入的
 *   `globalThis.isTauri = true`），不再嗅探内部对象 `__TAURI_INTERNALS__`：
 *   后者不是公共契约，且在部分加载时序/隔离环境下可能观测不到。
 * - 纯浏览器预览下 `isTauri()` 为 false：直接不渲染，顶栏右侧由 App 的拖拽逻辑
 *   另行降级（不调用任何窗口 API）；开发态打印一次诊断 warn，方便排查。
 * - 最大化状态通过 `onResized` 同步（系统最大化/还原、拖拽贴边吸附都会触发 resize），
 *   不依赖单次点击后的本地猜测。
 */
const IS_DEV = import.meta.env.DEV;

/** 窗口控制图标：10×10 网格、1px 描边，与 Windows 原生 caption 字形尺寸一致。 */
function MinimizeIcon() {
  return (
    <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true" focusable="false">
      <path d="M0 5h10" stroke="currentColor" strokeWidth="1" />
    </svg>
  );
}

function MaximizeIcon() {
  return (
    <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true" focusable="false">
      <rect
        x="0.5"
        y="0.5"
        width="9"
        height="9"
        fill="none"
        stroke="currentColor"
        strokeWidth="1"
      />
    </svg>
  );
}

function RestoreIcon() {
  return (
    <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true" focusable="false">
      <path
        d="M2.5 2.5V0.5h7v7h-2"
        fill="none"
        stroke="currentColor"
        strokeWidth="1"
      />
      <rect
        x="0.5"
        y="2.5"
        width="7"
        height="7"
        fill="none"
        stroke="currentColor"
        strokeWidth="1"
      />
    </svg>
  );
}

function CloseIcon() {
  return (
    <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true" focusable="false">
      <path d="M0.5 0.5l9 9M9.5 0.5l-9 9" stroke="currentColor" strokeWidth="1" />
    </svg>
  );
}

function reportWindowActionError(action: string, error: unknown): void {
  console.error(`WindowControls: ${action}失败`, error);
}

export function WindowControls() {
  // 首帧锁定运行时判定：isTauri() 读取的是全局标记，页面脚本阶段即已就绪，
  // 放进 state 初始化器可避免每次渲染重复读取全局对象。
  const [isTauriRuntime] = useState(isTauri);
  const [maximized, setMaximized] = useState(false);
  const warnedNotTauriRef = useRef(false);

  useEffect(() => {
    if (!isTauriRuntime) {
      // 仅开发态提示一次，便于诊断"打包后按钮消失"；不打扰终端用户（release 构建会被裁剪）。
      if (IS_DEV && !warnedNotTauriRef.current) {
        warnedNotTauriRef.current = true;
        console.warn(
          "[WindowControls] isTauri() === false：当前不是 Tauri 运行时，窗口控制按钮不渲染。",
          {
            isTauri: isTauri(),
            tauriFlag: (window as Window & { isTauri?: unknown }).isTauri,
            tauriInternals: "__TAURI_INTERNALS__" in window,
          },
        );
      }
      return;
    }
    const currentWindow = getCurrentWindow();
    let disposed = false;
    let unlisten: (() => void) | undefined;

    const syncMaximized = () => {
      void currentWindow
        .isMaximized()
        .then((value) => {
          if (!disposed) setMaximized(value);
        })
        .catch((error: unknown) => reportWindowActionError(tr("读取最大化状态"), error));
    };

    syncMaximized();
    void currentWindow
      .onResized(() => syncMaximized())
      .then((dispose) => {
        if (disposed) dispose();
        else unlisten = dispose;
      })
      .catch((error: unknown) => reportWindowActionError(tr("监听窗口尺寸"), error));

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const minimize = useCallback(() => {
    void getCurrentWindow()
      .minimize()
      .catch((error: unknown) => reportWindowActionError(tr("最小化窗口"), error));
  }, []);

  const toggleMaximize = useCallback(() => {
    void getCurrentWindow()
      .toggleMaximize()
      .catch((error: unknown) => reportWindowActionError(tr("切换最大化窗口"), error));
  }, []);

  const close = useCallback(() => {
    void getCurrentWindow()
      .close()
      .catch((error: unknown) => reportWindowActionError(tr("关闭窗口"), error));
  }, []);

  if (!isTauriRuntime) return null;

  return (
    <div
      className="bs-window-controls"
      role="group"
      aria-label={tr("窗口控制")}
      data-window-controls="true"
    >
      <button
        type="button"
        className="bs-window-btn"
        onClick={minimize}
        aria-label={tr("最小化窗口")}
        title={tr("最小化窗口")}
      >
        <MinimizeIcon />
      </button>
      <button
        type="button"
        className="bs-window-btn"
        onClick={toggleMaximize}
        aria-label={maximized ? tr("还原窗口") : tr("最大化窗口")}
        title={maximized ? tr("还原窗口") : tr("最大化窗口")}
      >
        {maximized ? <RestoreIcon /> : <MaximizeIcon />}
      </button>
      <button
        type="button"
        className="bs-window-btn bs-window-btn-close"
        onClick={close}
        aria-label={tr("关闭窗口")}
        title={tr("关闭 Blushift")}
      >
        <CloseIcon />
      </button>
    </div>
  );
}
