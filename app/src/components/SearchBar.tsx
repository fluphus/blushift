import { tr } from "../i18n/text.ts";
import { useRef, type ReactNode } from "react";
import "./SearchBar.css";

interface Props {
  label: string;
  placeholder: string;
  value: string;
  onChange: (text: string) => void;
  onSearch: () => void;
  disabled?: boolean;
  busy?: boolean;
  action?: string;
  children?: ReactNode;
}

/** 弹窗在捕获阶段处理 Esc，需先让输入法或非空搜索框接收。 */
export function searchOwnsEscape(event: KeyboardEvent) {
  return event.isComposing || event.keyCode === 229 ||
    (event.target instanceof HTMLInputElement && event.target.type === "search" && !!event.target.value);
}

/** 只在提交时检索。具体来源、语言、年份等过滤条件由调用方提供。 */
export function SearchBar({ label, placeholder, value, onChange, onSearch, disabled, busy, action = tr("搜索"), children }: Props) {
  const input = useRef<HTMLInputElement>(null);
  const composing = useRef(false);
  const canSubmit = !disabled && !busy && !!value.trim();
  function clear() {
    onChange("");
    input.current?.focus({ preventScroll: true });
  }

  return (
    <form className="bs-search" role="search" aria-label={label} aria-busy={!!busy}
      onCompositionStart={() => { composing.current = true; }}
      onCompositionEnd={() => { composing.current = false; }}
      onSubmit={(event) => {
        event.preventDefault();
        if (canSubmit && !composing.current) onSearch();
      }}>
      <div className="bs-search-query">
        <svg aria-hidden="true" className="bs-search-lens" width="16" height="16" viewBox="0 0 20 20"
          fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
          <circle cx="8.5" cy="8.5" r="6" /><path d="m13 13 4.4 4.4" />
        </svg>
        <input ref={input} type="search" enterKeyHint="search" autoComplete="off" spellCheck={false}
          value={value} placeholder={placeholder} aria-label={label} disabled={disabled}
          onChange={(e) => onChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.key !== "Escape" || !searchOwnsEscape(e.nativeEvent)) return;
            e.stopPropagation();
            if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229 || composing.current) return;
            e.preventDefault();
            clear();
          }} />
        <button type="button" className="bs-search-clear" aria-label={tr("清空") + label}
          disabled={!value || disabled} aria-hidden={!value}
          onMouseDown={(e) => e.preventDefault()} onClick={clear}>
          <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" fill="currentColor" fillRule="evenodd">
            <path d="M8 .5a7.5 7.5 0 1 1 0 15 7.5 7.5 0 1 1 0-15ZM5 6l2 2-2 2 1 1 2-2 2 2 1-1-2-2 2-2-1-1-2 2-2-2Z" />
          </svg>
        </button>
      </div>
      {children && <div className="bs-search-options">{children}</div>}
      <button type="submit" className="bs-search-submit" disabled={!canSubmit}>{busy ? tr("查询中") : action}</button>
    </form>
  );
}
