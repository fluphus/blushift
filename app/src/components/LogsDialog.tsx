import { tr } from "../i18n/text.ts";
import { useEffect, useId, useRef } from "react";
import type { RefObject } from "react";
import { searchOwnsEscape } from "./SearchBar";
import { LogsPanel } from "./LogsPanel";
import { useToast } from "./Toast";

export interface LogsDialogProps {
  /** 关闭弹窗（Esc / 遮罩 / 关闭按钮均由宿主编排）。 */
  onClose: () => void;
  /** 关闭后焦点归还的目标（通常是顶栏「日志」触发按钮）。 */
  returnFocusRef?: RefObject<HTMLElement | null>;
}

/** 弹窗内可聚焦元素（Tab 焦点循环用）。 */
const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled]):not([type='hidden'])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  "summary",
  "[tabindex]:not([tabindex='-1'])",
].join(",");

function focusableElements(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (element) => element.getClientRects().length > 0 || element === document.activeElement,
  );
}

/**
 * 运行日志弹窗（R111：日志从左侧整页导航改为顶栏模态）。
 *
 * - 打开时保存触发元素并把焦点移入弹窗（关闭按钮），关闭时把焦点还给触发元素；
 * - Escape / 点击遮罩 / 关闭按钮均可关闭；Tab 在弹窗内循环（简单焦点圈闭）；
 * - 约 90vw×85vh，日志列表在弹窗体内部滚动，不把整页撑高；
 * - 内容直接复用 `LogsPanel`（后端/依赖/播放器分流、筛选、导出、清空、打开目录、自动跟随全部保留）。
 */
export function LogsDialog({ onClose, returnFocusRef }: LogsDialogProps) {
  const titleId = useId();
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const closeButtonRef = useRef<HTMLButtonElement | null>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const markAllNotificationsRead = useToast().markAllNotificationsRead;

  // 打开弹窗即视为「用户已看到日志」：清通知未读（历史保留，通知 tab 仍可查看）。
  // 弹窗由宿主条件挂载，每次打开都会重新执行；LogsPanel 内部进入「通知」tab 时同样会清。
  useEffect(() => {
    markAllNotificationsRead();
  }, [markAllNotificationsRead]);

  // 打开：记录触发元素、锁背景滚动、把焦点移入弹窗；关闭：还原滚动与焦点。
  useEffect(() => {
    const active = document.activeElement;
    triggerRef.current = active instanceof HTMLElement ? active : null;
    const previousBodyOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    // 焦点先落到关闭按钮（可预测、可立即 Esc 退出），再交给用户的 Tab 浏览。
    closeButtonRef.current?.focus();
    return () => {
      document.body.style.overflow = previousBodyOverflow;
      // 优先把焦点还给打开弹窗时的元素；该元素已不在 DOM 时回退到宿主指定的触发按钮。
      const captured = triggerRef.current;
      const fallback = returnFocusRef?.current ?? null;
      const target =
        captured !== null && captured.isConnected
          ? captured
          : fallback !== null && fallback.isConnected
            ? fallback
            : null;
      if (target !== null) target.focus();
      triggerRef.current = null;
    };
  }, [returnFocusRef]);

  // Escape 关闭 + Tab 焦点圈闭（键盘用户在弹窗内循环，不会 Tab 到背后被遮住的页面）。
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        if (searchOwnsEscape(event)) return;
        event.preventDefault();
        event.stopPropagation();
        onClose();
        return;
      }
      if (event.key !== "Tab") return;
      const dialog = dialogRef.current;
      if (dialog === null) return;
      const focusables = focusableElements(dialog);
      if (focusables.length === 0) {
        event.preventDefault();
        dialog.focus();
        return;
      }
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const current = document.activeElement;
      if (!(current instanceof HTMLElement) || !dialog.contains(current)) {
        event.preventDefault();
        first.focus();
      } else if (!event.shiftKey && current === last) {
        event.preventDefault();
        first.focus();
      } else if (event.shiftKey && current === first) {
        event.preventDefault();
        last.focus();
      }
    };
    // 捕获 Tab 和关闭操作，搜索框优先处理清空。
    document.addEventListener("keydown", onKeyDown, true);
    return () => document.removeEventListener("keydown", onKeyDown, true);
  }, [onClose]);

  return (
    <div
      className="logs-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        // 只有点在遮罩本身（不是弹窗内部冒泡）才关闭，避免拖选日志时误关。
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        ref={dialogRef}
        className="logs-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
      >
        <header className="logs-dialog-head">
          <h2 id={titleId} className="logs-dialog-title">
            {tr("运行日志")}
          </h2>
          <div className="logs-dialog-head-actions">
            <button
              ref={closeButtonRef}
              type="button"
              className="icon-close"
              aria-label={tr("关闭运行日志")}
              title={tr("关闭 (Esc)")}
              onClick={onClose}
            >
              ×
            </button>
          </div>
        </header>
        <div className="logs-dialog-body">
          <LogsPanel />
        </div>
      </div>
    </div>
  );
}
