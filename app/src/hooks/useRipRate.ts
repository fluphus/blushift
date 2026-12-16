import { useEffect, useRef, useState } from "react";
import { advanceRipRate } from "../lib/ripRate";
import type { RipRateInput, RipRateStats, RipRateWindow } from "../lib/ripRate";

export interface UseRipRateOptions extends Omit<RipRateInput, "nowMs"> {
  /** 新任务或新的字节计数阶段各自从空窗口开始。 */
  jobId: string | null;
}

/** 单任务面板与全局任务表共用采样规则。时钟仅更新耗时和过期状态。 */
export function useRipRate({ jobId, ...options }: UseRipRateOptions): RipRateStats | null {
  const [, tick] = useState(0);
  const active = jobId !== null && !options.terminal;
  const history = useRef<{ jobId: string; window: RipRateWindow } | null>(null);

  useEffect(() => {
    if (!active) return;
    const timer = window.setInterval(() => tick((n) => n + 1), 500);
    return () => window.clearInterval(timer);
  }, [active]);

  const previous = history.current?.jobId === jobId ? history.current.window : undefined;
  const next = jobId === null ? null : advanceRipRate({ ...options, nowMs: Date.now() }, previous);
  useEffect(() => {
    history.current = jobId !== null && next ? { jobId, window: next } : null;
  }, [jobId, next]);
  return next?.stats ?? null;
}
