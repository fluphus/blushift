import { tr } from "../../i18n/text.ts";
import { useEffect, useRef, useState } from "react";
import { copyText } from "../../lib/clipboard";

export interface MakemkvCopyButtonProps {
  /** 要复制的完整文本（原样，不做转义/截断）。 */
  text: string;
  /** 文案后缀（`aria-label`/`title` = `复制${label}`）。 */
  label: string;
  disabled?: boolean;
}

/**
 * MakeMKV 工具页内的复制按钮（路径 / argv / 原始输出 / 错误原文）。
 *
 * 复制态回退定时器在卸载/连点时清理（与既有 `CopyButton` 同策略）。
 */
export function MakemkvCopyButton({ text, label, disabled = false }: MakemkvCopyButtonProps) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    [],
  );
  return (
    <button
      type="button"
      className="btn small ghost"
      aria-label={tr("复制{0}", label)}
      title={tr("复制{0}", label)}
      disabled={disabled}
      onClick={() => {
        void copyText(text).then((ok) => {
          setCopied(ok);
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            timerRef.current = null;
            setCopied(false);
          }, 1500);
        });
      }}
    >
      {copied ? tr("已复制") : tr("复制")}
    </button>
  );
}
