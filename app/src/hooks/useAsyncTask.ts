import { useCallback, useRef, useState } from "react";

/**
 * 单个组件的异步动作守卫：
 * - 同一时间最多一个动作在跑（重复点击直接忽略，返回 false）；
 * - 自动维护 loading 态（`pending` = 当前动作 key，`null` = 空闲）；
 * - 动作抛错时调用 `onError(error, key)`，不向调用方冒泡（返回值 false）。
 */
export interface AsyncTask {
  /** 当前进行中的动作 key；null = 空闲。 */
  pending: string | null;
  /** 是否有动作在跑（`pending !== null` 的布尔便捷值，可直接给 disabled/条件渲染）。 */
  busy: boolean;
  /** 执行动作；已有动作在跑时返回 false。 */
  run: (key: string, action: () => Promise<void>) => Promise<boolean>;
}

export function useAsyncTask(onError?: (error: unknown, key: string) => void): AsyncTask {
  const [pending, setPending] = useState<string | null>(null);
  const pendingRef = useRef<string | null>(null);
  const onErrorRef = useRef(onError);
  // 每次渲染刷新回调，避免长生命周期 run 捕获过期闭包。
  onErrorRef.current = onError;

  const run = useCallback(async (key: string, action: () => Promise<void>): Promise<boolean> => {
    if (pendingRef.current !== null) return false;
    pendingRef.current = key;
    setPending(key);
    try {
      await action();
      return true;
    } catch (error) {
      onErrorRef.current?.(error, key);
      return false;
    } finally {
      pendingRef.current = null;
      setPending(null);
    }
  }, []);

  return { pending, busy: pending !== null, run };
}
