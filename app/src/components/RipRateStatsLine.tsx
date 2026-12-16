/**
 * R133：抓取统计紧凑行（BD/DVD 与 CD 进度条下方共用）。
 *
 * 文案由纯函数 `describeRipRate` 生成：
 * - 可测阶段：`1.8x · 23.4 MB/s · 已用 02:15 · 剩余 03:40`；
 * - 校验/重试/编码/HK/停滞：`校验中 · 已用 02:15`（不显示错误速度）；
 * - 终态：`已用 02:15`（只保留总耗时）。
 *
 * 可访问性：`role="group"` + `aria-label` 提供整行读屏文本；不做 `aria-live`，避免每
 * 500ms 的「已用」刷新打断读屏（进度卡本身已是 `aria-live="polite"`）。窄窗时各段
 * `flex-wrap` 换行、数值段 `nowrap` 不拆散。
 */

import { tr } from "../i18n/text.ts";
import { describeRipRate, formatRipDuration } from "../lib/ripRate";
import type { RipRateStats } from "../lib/ripRate";

/** 侧栏显示剩余时间，任务详情显示已用时间。保留任务编号供悬停核对。 */
export function RipTaskTime({ jobId, elapsed }: {
  jobId: string | null;
  elapsed?: number | null;
}) {
  return (
    <span className="card-meta" title={jobId ?? undefined} aria-live="off">
      {elapsed != null ? tr("已用 {0}", formatRipDuration(elapsed)) : jobId}
    </span>
  );
}

export interface RipRateStatsLineProps {
  /** 速度统计（`null` = 无任务，不渲染）。 */
  stats: RipRateStats | null;
  /** 是否终态（只显示总耗时）。 */
  terminal?: boolean;
  className?: string;
}

export function RipRateStatsLine({ stats, terminal = false, className }: RipRateStatsLineProps) {
  if (stats === null) return null;
  const display = describeRipRate(stats, terminal);
  const label = tr("进度统计：{0}", display.text);
  return (
    <div
      className={`rip-rate-stats${className !== undefined ? ` ${className}` : ""}`}
      role="group"
      aria-label={label}
      title={label}
    >
      {display.parts.map((part, index) => (
        <span className="rip-rate-part" key={`${index}:${part}`}>
          {index > 0 ? (
            <span className="rip-rate-sep" aria-hidden="true">
              ·
            </span>
          ) : null}
          <span className="rip-rate-item">{part}</span>
        </span>
      ))}
    </div>
  );
}
