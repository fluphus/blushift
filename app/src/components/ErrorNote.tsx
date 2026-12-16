import { tr } from "../i18n/text.ts";
import { useEffect, useRef, useState } from "react";
import { copyText } from "../lib/clipboard";

export interface ErrorNoteProps {
  title: string;
  /** 主错误文本（Tauri reject 的字符串原文）。 */
  message: string;
  /** 可操作提示（如错误码含义）；与 message 分开显示。 */
  hint?: string | null;
  onDismiss?: () => void;
}

/**
 * 页内错误卡片（用于“预期内”的诊断失败，如 SCSI 权限不足）：
 * 可关闭、可复制（复制 title + message + hint 全文），`role="alert"`。
 * 复制态回退定时器在卸载/连点时清理（R29 Minor 2）。
 */
export function ErrorNote({ title, message, hint = null, onDismiss }: ErrorNoteProps) {
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const copyTimerRef = useRef<number | null>(null);
  const payload = [title, message, hint ?? ""].filter((part) => part !== "").join("\n");

  useEffect(
    () => () => {
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const handleCopy = async () => {
    const ok = await copyText(payload);
    setCopyState(ok ? "copied" : "failed");
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null;
      setCopyState("idle");
    }, 2000);
  };

  return (
    <div className="error-note" role="alert">
      <div className="error-note-body">
        <div className="error-note-title">{title}</div>
        <div className="error-note-message">{message}</div>
        {hint !== null && hint !== "" && <div className="error-note-hint">{hint}</div>}
      </div>
      <div className="error-note-actions">
        <button type="button" className="btn small ghost" onClick={() => void handleCopy()}>
          {copyState === "copied" ? tr("已复制") : copyState === "failed" ? tr("复制失败") : tr("复制")}
        </button>
        {onDismiss !== undefined && (
          <button
            type="button"
            className="icon-close"
            aria-label={tr("关闭错误提示")}
            title={tr("关闭")}
            onClick={onDismiss}
          >
            ×
          </button>
        )}
      </div>
    </div>
  );
}
