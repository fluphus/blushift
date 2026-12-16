import { useLayoutEffect, useRef } from "react";

type Option<T> = { value: T; label: string };

/** 不等宽的分段按钮。只移动选中标记，按键、文字和焦点留在各自的位置。 */
export function SegmentedControl<T extends string>({ label, options, value, onChange, disabled, underline }: {
  label: string;
  options: readonly Option<T>[];
  value: T;
  onChange: (next: T) => void;
  disabled?: boolean;
  underline?: boolean;
}) {
  const target = useRef<HTMLSpanElement>(null);
  const previous = useRef<HTMLSpanElement | null>(null);
  useLayoutEffect(() => {
    const next = target.current;
    const last = previous.current;
    previous.current = next;
    if (!next || !last?.isConnected || next === last ||
      matchMedia("(prefers-reduced-motion: reduce), (forced-colors: active)").matches) return;
    // 连按时从上次动画的当前位置出发。换行后直接切换，避免扫过别的按钮。
    const from = last.getBoundingClientRect();
    const to = next.getBoundingClientRect();
    last.getAnimations().forEach((a) => a.cancel());
    if (!from.width || !to.width || Math.abs(from.top - to.top) > 1) return;
    next.animate([
      { transform: `translateX(${from.left - to.left}px) scaleX(${from.width / to.width})` },
      { transform: "none" },
    ], { duration: 310, easing: getComputedStyle(next).getPropertyValue("--spring-slide").trim() || "ease-out" });
  }, [value]);
  return (
    <div className="segmented-control" data-underline={underline || undefined} role="group" aria-label={label}>
      {options.map((option) => (
        <button key={option.value} type="button" aria-pressed={value === option.value} disabled={disabled}
          onClick={() => onChange(option.value)}>
          <span ref={value === option.value ? target : null} className="segment-highlight" aria-hidden="true" />
          {option.label}
        </button>
      ))}
    </div>
  );
}
