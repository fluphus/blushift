import { labels, tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { CD_PIPELINE_PHASES, cdPhaseLabel, cdPhaseReached } from "../lib/cd";
import type { CdRipJobScope } from "../lib/parallelRipJobs";
import type { RipRateStats } from "../lib/ripRate";
import type { CdPhase } from "../lib/types";
import { RipRateStatsLine, RipTaskTime } from "./RipRateStatsLine";

const stepHelp: Partial<Record<CdPhase, string>> = labels({
  probing: "读取光盘的曲目表（TOC）",
  reading: "读取音频数据，必要时重试",
  htoa: "检查第一首曲目前是否有隐藏音轨（HTOA）",
  encoding: "编码为无损 FLAC 音频",
  verifying: "按抓轨选项执行 AccurateRip 和 CTDB 校验",
  writing: "保存音频、曲目表和抓轨报告",
});

interface Props {
  job: CdRipJobScope;
  rate: RipRateStats | null;
  elapsed?: number | null;
}

export function CdRipProgress({ job, rate, elapsed }: Props) {
  const progress = job.progress ?? job.active;
  const duration = elapsed ?? (job.terminal ? rate?.elapsedSeconds : null);
  const phase = job.phase ?? "probing";
  const stopped = phase === "error" || phase === "cancelled";
  const current = stopped ? job.stoppedAt?.phase : phase;
  const value = stopped ? job.stoppedAt?.percent : phase === "done" ? 100 : job.percent;
  const percent = value == null ? null : Math.min(100, Math.max(0, Math.round(value)));
  const stalled = (progress?.stallSeconds ?? 0) > 0 && !job.terminal;
  const moving = !stalled && !job.cancelBusy && !job.terminal;
  const detail = [
    progress?.track != null && tr("音轨 {0}", progress.track),
    progress?.round && tr("第 {0} 轮重抓", progress.round),
    progress?.attempt != null && (progress.attempt > 1 || (progress.maxAttempts ?? 0) > 1) &&
      tr("第 {0}{1} 次读取", progress.attempt, progress.maxAttempts ? "/" + progress.maxAttempts : ""),
  ].filter(Boolean).join(" · ");
  const status = stopped && current ? cdPhaseLabel(phase) + " · " + cdPhaseLabel(current)
    : job.cancelBusy ? tr("正在取消") : stalled ? tr("读盘停滞") : cdPhaseLabel(phase);

  return (
    <section className="cd-rip-progress" aria-label={tr("抓轨进度")} data-stopped={stopped || undefined}>
      <ol className="cd-phase-list" aria-label={tr("抓轨流程")}>
        {CD_PIPELINE_PHASES.map((step) => {
          const here = step === current;
          const passed = current && !here && cdPhaseReached(current, step);
          return (
            <li key={step} title={stepHelp[step]} className="cd-phase"
              data-state={passed ? "complete" : here ? stopped ? "stopped" : "current" : undefined}
              aria-current={here && !stopped ? "step" : undefined}>
              {passed ? (
                <>
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor"
                    strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                    <path d="m2.8 8.6 3.4 3.1 7-7.2" />
                  </svg>
                  <span className="visually-hidden">{tr("已完成")}</span>
                </>
              ) : here && (
                <span className={moving ? "cd-step-spinner" : "cd-step-pause"} aria-hidden="true" />
              )}
              {cdPhaseLabel(step)}
            </li>
          );
        })}
      </ol>
      {percent !== null && (
        <div className="cd-progress" role="progressbar" aria-valuemin={0} aria-valuemax={100}
          aria-valuenow={percent} aria-label={tr("抓轨进度")} aria-valuetext={status + " " + percent + "%"}>
          <div className="cd-progress-fill" style={{ width: percent + "%" }} />
        </div>
      )}
      <div className="cd-rip-status">
        <span className="visually-hidden" role="status">{status}</span>
        {percent !== null && <strong>{percent}%</strong>}
        {job.terminal && <span>{status}</span>}
        {detail && <span>{detail}</span>}
        {!job.terminal && <TaskDetails message={job.message} />}
        {duration != null && <RipTaskTime jobId={job.jobId} elapsed={duration} />}
      </div>
      {!job.terminal && <RipRateStatsLine stats={rate} />}
      {stalled && (
        <p className="hint-line" role="status">
          {tr("连续 {0} 秒没有进展，已停止这次读取。{1}",
            progress?.stallSeconds,
            progress?.fallback === "overreadDisabled" ? tr("将关闭超读后重试。")
            : progress?.fallback ? tr("将按 {0} 重试。", progress.fallback) : tr("正在检查能否重试。"),
          )}
        </p>
      )}
    </section>
  );
}
