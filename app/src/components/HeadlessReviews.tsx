import { memo, useMemo, useState } from "react";
import { labels, tr } from "../i18n/text.ts";
import { useLanguage } from "../i18n/useLanguage";
import { formatElapsedMs, titleMplsLabel, titleSizeLabel } from "../lib/bdrip";
import { driveHasWork, reviewChoices } from "../lib/driveAutomation";
import { discIdentity } from "../lib/discGuide";
import { formatDriveBadge, normalizeDriveId } from "../lib/format";
import type { HeadlessReviewDto } from "../lib/types";
import { useOptionalGlobalTaskMonitor } from "./GlobalTaskMonitor";
import { OpenCaptureButton } from "./ExistingCaptureHint";
import { useToast } from "./Toast";
import { automation, type useDriveAutomation } from "./useDriveAutomation";
import "./DriveAutomation.css";

const REASONS = labels({
  similar: "多个视频时长接近，请对照播放列表选择。",
  manual: "这台光驱设为每次选片，请勾选要保存的视频。",
  ambiguous: "无法确定要保存哪些视频，请手动选片。",
  duplicate: "这组视频已保存过。如需再次保存，请勾选视频。",
});

interface Props {
  state: ReturnType<typeof useDriveAutomation>;
  drive?: string;
  blocked?: boolean;
  disabled?: boolean;
}

function episodeCode(season: number | null, episode: number | null, end: number | null) {
  if (episode == null) return "";
  const pad = (value: number) => String(value).padStart(2, "0");
  const series = season == null ? "" : `S${pad(season)}`;
  const range = end != null && end > episode ? `–E${pad(end)}` : "";
  return `${series}E${pad(episode)}${range}`;
}

interface TitleListProps {
  review: HeadlessReviewDto;
  selectable: ReadonlySet<number>;
  recommended: ReadonlySet<number>;
  selected: ReadonlySet<number>;
  locked: boolean;
}

// 光盘可能包含数百条播放列表。其他设备的进度、租约和表单输入不需要重画它们。
const ReviewTitles = memo(function ReviewTitles({ review, selectable, recommended, selected, locked }: TitleListProps) {
  useLanguage();
  const { titles, reviewId } = review;
  const matches = useMemo(() => new Map(
    titles.guide?.matches?.map((match) => [match.titleId, match]),
  ), [titles.guide]);

  function toggle(id: number) {
    if (locked || !selectable.has(id)) return;
    const next = new Set(selected);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    automation.select(reviewId, next);
  }

  return (
    <div className="automation-review-titles">
      {titles.titles.map((title, index) => {
        const match = matches.get(title.id);
        const name = match?.name?.trim() || title.name?.trim();
        const original = title.name?.trim();
        const code = match && (episodeCode(match.season, match.episode, match.endEpisode) ||
          (match.kind === "Special" ? tr("特别篇") : ""));
        const allowed = selectable.has(title.id);
        const marker = !allowed ? title.suspectedFake ? tr("疑似假轨道，禁止选择") : tr("无法选择此标题")
          : recommended.has(title.id) ? tr("推荐") : null;
        const details = [
          title.durationSeconds != null ? formatElapsedMs(title.durationSeconds * 1000) : title.durationLabel,
          (title.sourceMplsRaw || title.sourceMpls != null) && titleMplsLabel(title),
          title.chapters != null && tr("{0} 章", title.chapters),
          (title.sizeString || title.sizeBytes != null) && titleSizeLabel(title),
          title.videoResolution,
        ].filter(Boolean).join(" · ");
        return (
          <label key={`${title.id}:${index}`} className="automation-title" data-blocked={!allowed || undefined}>
            <input type="checkbox" checked={allowed && selected.has(title.id)}
              aria-label={[tr("标题 #{0}", title.id), code, name, marker, details].filter(Boolean).join(" · ")}
              disabled={locked || !allowed} onChange={() => toggle(title.id)} />
            <span className="automation-title-info">
              <span className="automation-title-name">
                <b>#{title.id}</b>
                {code && <span className="mono">{code}</span>}
                {name && <span>{name}{original && original !== name && ` · ${original}`}</span>}
                {marker && <strong data-tone={allowed ? undefined : "warn"}>{marker}</strong>}
              </span>
              {(details || title.segmentMap) && (
                <span className="automation-title-meta">
                  {details && <span>{details}</span>}
                  {title.segmentMap && <span className="automation-title-segments" title={title.segmentMap}>
                    {tr("片段顺序 {0}", title.segmentMap)}
                  </span>}
                </span>
              )}
            </span>
          </label>
        );
      })}
    </div>
  );
});

function HeadlessReview({ state, review, blocked, disabled }: Props & { review: HeadlessReviewDto }) {
  const toast = useToast();
  const tasks = useOptionalGlobalTaskMonitor();
  const { titles, reviewId } = review;
  const { language } = useLanguage();
  const identity = discIdentity(titles.guide, language);
  const label = [identity.name || titles.disc?.name, identity.disc].filter(Boolean).join(" · ");
  const [expanded, setExpanded] = useState(false);
  const longSegments = useMemo(() => titles.titles.some((title) =>
    (title.segmentMap?.length ?? 0) > 24), [titles.titles]);
  const submitting = state.resolving.get(reviewId);
  const { selectable, recommended, initial } = useMemo(() => reviewChoices(review), [review]);
  const selected = state.selections.get(reviewId) ?? initial;
  const ids = useMemo(() => Array.from(selectable).filter((id) => selected.has(id)), [selectable, selected]);
  const drive = normalizeDriveId(review.drive);
  const badge = formatDriveBadge(review.drive);
  const busy = !!blocked || !drive || !!(tasks && (!tasks.leasesLoaded || tasks.leasesByDrive.has(drive) ||
    tasks.activeRips.some((job) => job.drive === drive) || tasks.activeProbes.some((job) => job.drive === drive))) ||
    !!(state.status && driveHasWork(state.status, review.drive));
  const locked = !state.canResolve || !!disabled || !!submitting || !!state.action || !!state.readError;

  async function resolve(ignore: boolean) {
    const latest = automation.getSnapshot();
    if (locked || latest.action || latest.resolving.has(reviewId) || (!ignore && (busy || !ids.length))) return;
    try {
      const next = await automation.resolve(review, ignore ? null : ids);
      const result = next.lastResult;
      if (!ignore && result && normalizeDriveId(result.drive) === drive && result.outcome !== "success" &&
          result.finishedAt !== latest.status?.lastResult?.finishedAt && !driveHasWork(next, review.drive)) {
        toast.push({
          source: "user", kind: result.outcome === "failed" ? "error" : "warn",
          title: tr("{0} 的选片操作失败", badge), message: result.message,
        });
        return;
      }
      toast.push({
        source: "user", kind: ignore ? "info" : "success",
        message: ignore ? tr("已忽略 {0} 的本次选片。", badge) : tr("已提交 {0} 的 MKV 保存任务。", badge),
      });
    } catch (error) {
      toast.pushError(tr("{0} 的选片操作失败", badge), error, undefined, "user");
    }
  }

  return (
    <section className="automation-review" data-expanded={expanded || undefined} aria-label={tr("{0} 待确认", badge)}>
      <header className="automation-review-heading">
        <strong>{tr("{0} 待确认", badge)}</strong>
        {label && <span title={identity.detail || titles.disc?.name || undefined}>{label}</span>}
        <span className="automation-review-count" role="status">{tr("已选 {0}/{1}", ids.length, selectable.size)}</span>
      </header>
      <p className="automation-review-reason">
        <span>{REASONS[review.reason]}</span>
        {review.reason === "duplicate" && review.duplicateJobId &&
          <OpenCaptureButton jobId={review.duplicateJobId} />}
        {longSegments && <button type="button" className="btn small ghost" aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}>{expanded ? tr("收起片段顺序") : tr("展开片段顺序")}</button>}
      </p>
      <ReviewTitles review={review} selectable={selectable} recommended={recommended}
        selected={selected} locked={locked} />
      {!selectable.size && <p role="status">{tr("没有可安全保存的视频，可以忽略本次选片。")}</p>}
      {!state.canResolve ? <p>{tr("此端无法处理选片，请在支持此操作的客户端确认。")}</p> : (
        <div className="automation-review-actions">
          <button className="btn small primary" type="button" disabled={locked || busy || !ids.length}
            onClick={() => void resolve(false)}>
            {submitting === "save" ? tr("提交中…") : tr("确认并保存 MKV")}
          </button>
          <button className="btn small" type="button" disabled={locked} onClick={() => void resolve(true)}>
            {submitting === "ignore" ? tr("提交中…") : tr("忽略本次")}
          </button>
          {recommended.size > 0 && (
            <button className="btn small ghost" type="button" disabled={locked}
              onClick={() => automation.select(reviewId, recommended)}>{tr("选择推荐项")}</button>
          )}
          {selectable.size > 0 && (
            <button className="btn small ghost" type="button" disabled={locked || !ids.length}
              onClick={() => automation.select(reviewId, new Set())}>{tr("清空选择")}</button>
          )}
          {busy && <span role="status">{tr("光驱正在使用中。")}</span>}
        </div>
      )}
    </section>
  );
}

export function HeadlessReviews(props: Props) {
  const { state, drive } = props;
  const reviews = state.status?.reviews?.filter((item) =>
    !drive || normalizeDriveId(item.drive) === normalizeDriveId(drive));
  if (!reviews?.length) return null;
  return (
    <div className="automation-reviews">
      {reviews.map((review) => <HeadlessReview key={review.reviewId} {...props} review={review} />)}
    </div>
  );
}
