import { tr } from "../i18n/text.ts";
import type { BlushiftBrandState } from "./GlobalTaskMonitor";

export interface BlushiftWordmarkProps {
  state: BlushiftBrandState;
  /**
   * `GlobalTaskMonitor` 计算的品牌状态原因（`brandReason`）。
   */
  reason?: string;
  onViewError?: () => void;
}

/** f 的颜色和周期由任务状态决定。读屏器始终读完整名称。 */
export function BlushiftWordmark({
  state,
  reason,
  onViewError,
}: BlushiftWordmarkProps) {
  const reasonText = reason?.trim();
  return (
    <div
      className={`bs-brand bs-state-${state}`}
      title={reasonText || undefined}
    >
      <div className="bs-brand-plate">
        <div className="bs-wordmark" role="img" aria-label="Blushift" key={state}>
          <span>Blushi</span>
          <span className="bs-wordmark-f">f</span>
          <span>t</span>
        </div>

        {state === "error" && onViewError !== undefined && (
          <button
            type="button"
            className="bs-fault-ack"
            onClick={onViewError}
            title={reasonText}
            aria-label={reasonText ? tr("查看错误日志，{0}", reasonText) : tr("查看错误日志")}
          >
            {tr("错误")}
          </button>
        )}
      </div>

      <span className="bs-brand-reason" role="status">{reasonText}</span>
    </div>
  );
}
