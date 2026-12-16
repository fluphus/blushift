import { tr } from "../../i18n/text.ts";
import { useLayoutEffect, useId, useRef, useState } from "react";
import type { ReactNode } from "react";

export interface RiskConfirmDialogProps {
  title: string;
  /** 风险说明正文（可含列表/强调；不要放可执行内容）。 */
  children: ReactNode;
  /** 额外只读细节（如即将执行的 argv 预览）；null = 不展示。 */
  detail?: string | null;
  /** 只在需要核对设备、命令或写入目标时显示。 */
  acknowledgement?: string;
  /** 主按钮文案（默认「确认执行」）。 */
  confirmLabel?: string;
  /** 执行中（按钮禁用，禁止重复提交）。 */
  busy?: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}

/**
 * 危险操作二次确认弹窗（R81）。
 *
 * - 用户点击本次操作按钮后才能提交 `confirmRisk`。自定义命令还要核对目标。
 * - Escape / 点击遮罩 / 取消按钮都会关闭且不执行；
 * - 打开时聚焦「取消」按钮（安全默认），`role=dialog` + `aria-modal`。
 */
export function RiskConfirmDialog({
  title,
  children,
  detail = null,
  acknowledgement,
  confirmLabel = tr("确认执行"),
  busy = false,
  onCancel,
  onConfirm,
}: RiskConfirmDialogProps) {
  const [checked, setChecked] = useState(false);
  const needsCheck = Boolean(acknowledgement) && !checked;
  const titleId = useId();
  const descId = useId();
  const cancelRef = useRef<HTMLButtonElement | null>(null);

  const dialogRef = useRef<HTMLDialogElement | null>(null);
  useLayoutEffect(() => {
    const dialog = dialogRef.current!;
    dialog.showModal();
    cancelRef.current?.focus();
    return () => dialog.close();
  }, []);

  return (
    <dialog
      ref={dialogRef}
      className="modal-backdrop"
      aria-labelledby={titleId}
      aria-describedby={descId}
      onCancel={(event) => {
        event.preventDefault();
        if (!busy) onCancel();
      }}
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !busy) onCancel();
      }}
    >
      <div className="modal-card risk-dialog">
        <h2 id={titleId} className="modal-title">
          {title}
        </h2>
        <div id={descId} className="risk-dialog-body">
          {children}
        </div>
        {detail && <pre className="modal-detail">{detail}</pre>}
        {acknowledgement && (
          <label className="check-row risk-ack">
            <input
              type="checkbox"
              checked={checked}
              onChange={(event) => setChecked(event.target.checked)}
            />
            <span>{acknowledgement}</span>
          </label>
        )}
        <div className="actions">
          <button
            ref={cancelRef}
            type="button"
            className="btn ghost"
            onClick={onCancel}
            disabled={busy}
          >
            {tr("取消")}
          </button>
          <button
            type="button"
            className={acknowledgement ? "btn danger" : "btn primary"}
            onClick={onConfirm}
            disabled={needsCheck || busy}
            title={needsCheck ? tr("请先核对目标和命令") : undefined}
          >
            {busy ? tr("执行中…") : confirmLabel}
          </button>
        </div>
      </div>
    </dialog>
  );
}
