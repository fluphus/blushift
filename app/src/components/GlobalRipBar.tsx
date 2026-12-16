import { tr } from "../i18n/text.ts";
import { useRipRate } from "../hooks/useRipRate";
import { formatDriveBadge } from "../lib/format";
import { clampRipPercent, formatRipDuration, formatRipMBps } from "../lib/ripRate";
import type { RipRateStats } from "../lib/ripRate";
import type { GlobalActiveRipItem } from "./GlobalTaskMonitor";
import type { PlayStationActivity } from "./PlatformSupportCard";

interface GlobalRipBarProps {
  items: readonly GlobalActiveRipItem[];
  onSelectItem: (item: GlobalActiveRipItem) => void;
  onCancelItem: (item: GlobalActiveRipItem) => Promise<void>;
  playStation: PlayStationActivity | null;
  onSelectPlayStation: (drive: string | null) => void;
}

interface RipRow {
  key: string;
  source: string;
  label: string;
  phase: string;
  detail?: string | null;
  percent: number | null;
  stats: RipRateStats | null;
  stalled?: boolean;
  estimated?: boolean;
  cancelBusy: boolean;
  select: () => void;
  cancel: () => Promise<void>;
}

function summary(rows: readonly RipRow[]) {
  if (rows.length === 0) return tr("空闲");
  if (rows.length === 1) return rows[0].label;
  let total = 0;
  for (const row of rows) {
    const speed = row.stats?.speedBytesPerSec;
    if (speed == null) return tr("{0} 项", rows.length);
    total += speed;
  }
  return tr("共 {0}", formatRipMBps(total));
}

function RipTask({ row }: { row: RipRow }) {
  const { source, stats, phase, percent, label, cancelBusy } = row;
  const speed = stats?.speedBytesPerSec;
  const percentRate = stats?.percentPerSec;
  const rate = speed != null ? formatRipMBps(speed)
    : percentRate && percentRate > 0 ? tr("{0}%/分", (percentRate * 60).toFixed(1))
    : stats?.stageNote ?? phase;
  const multiple = stats?.speedX != null ? `${stats.speedX.toFixed(1)}×` : null;
  const elapsed = stats?.elapsedSeconds != null ? tr("已用 {0}", formatRipDuration(stats.elapsedSeconds)) : null;
  const eta = stats?.etaSeconds != null ? tr("剩余 {0}", formatRipDuration(stats.etaSeconds)) : null;
  const details = [
    source, label, phase, row.detail, percent !== null && `${percent.toFixed(1)}%`,
    rate !== phase && rate, multiple, elapsed, eta,
    row.estimated && speed != null && tr("速度按视频大小估算"),
  ].filter(Boolean).join(" · ");

  return (
    <div className={row.stalled ? "bs-rip-row is-stalled" : "bs-rip-row"}>
      <button
        type="button"
        className="bs-rip-jump"
        title={tr("查看任务 · {0}", details)}
        aria-label={tr("查看 {0}", details)}
        onClick={row.select}
      />
      <span className="bs-rip-line" aria-hidden="true">
        <span className="bs-rip-source">{source.replace(/^\/dev\//, "")}</span>
        {speed != null ? (
          <span className="bs-rip-rate">
            <strong>{(speed / 1_000_000).toFixed(1)}</strong> MB/s
          </span>
        ) : <span className="bs-rip-stage">{rate}</span>}
        {multiple && <span className="bs-rip-multiple">{multiple}</span>}
      </span>
      <button
        type="button"
        className="bs-rip-stop"
        onClick={() => void row.cancel()}
        disabled={cancelBusy}
        title={tr("仅停止 {0} 的{1}", source, label)}
        aria-label={tr("{0} {1} 的{2}", cancelBusy ? tr("正在停止") : tr("停止"), source, label)}
      >
        <svg width="17" height="17" viewBox="0 0 18 18" fill="none" aria-hidden="true">
          <circle cx="9" cy="9" r="7.25" stroke="currentColor" strokeWidth="1.4" />
          <rect x="6" y="6" width="6" height="6" rx="1" fill="currentColor" />
        </svg>
      </button>
      <div className="bs-rip-detail">
        {percent !== null && (
          <>
            <span>{Math.round(percent)}%</span>
            <span
              className="bs-rip-track"
              role="progressbar"
              aria-label={tr("{0} {1}进度", source, label)}
              aria-valuenow={Math.round(percent)}
              aria-valuetext={`${percent.toFixed(1)}%，${phase}`}
            >
              <span style={{ width: `${percent}%` }} />
            </span>
          </>
        )}
        <span>{eta ?? elapsed ?? (rate === phase ? label : phase)}</span>
      </div>
    </div>
  );
}

/** 导航和任务列表分别滚动，切换工作区保留所有活动任务。 */
export function GlobalRipBar({
  items, onSelectItem, onCancelItem, playStation, onSelectPlayStation,
}: GlobalRipBarProps) {
  const rows: RipRow[] = items.map((item) => ({
    key: `${item.kind}:${item.jobId}`,
    source: item.drive === null ? tr("本地") : item.driveBadge,
    label: item.kindLabel,
    phase: item.phaseLabel,
    detail: item.drive === null ? item.driveBadge : item.subLabel,
    percent: item.percent,
    stats: item.rateStats,
    stalled: item.stalled,
    estimated: item.kind === "bdRip",
    cancelBusy: item.cancelBusy,
    select: () => onSelectItem(item),
    cancel: () => onCancelItem(item),
  }));

  // PS3 原盘、解密与导出是独立字节流，切换阶段时重置采样。无字节数时只显示阶段。
  const bytes = playStation?.bytes;
  const percent = bytes && bytes.totalBytes > 0
    ? clampRipPercent(100 * bytes.processedBytes / bytes.totalBytes) : null;
  const stats = useRipRate({
    jobId: playStation && bytes ? `${playStation.taskId}:${bytes.phase}` : null,
    mediaKind: "unknown",
    phase: "ripping",
    terminal: false,
    startedAtMs: null,
    percent: percent ?? 0,
    processedBytes: bytes?.processedBytes,
    totalBytes: bytes?.totalBytes,
  });
  if (playStation) {
    rows.push({
      key: `ps:${playStation.taskId}`,
      source: playStation.drive ? formatDriveBadge(playStation.drive) : tr("本地"),
      label: playStation.label,
      phase: playStation.phaseLabel,
      percent,
      stats,
      cancelBusy: playStation.cancelBusy,
      select: () => onSelectPlayStation(playStation.drive),
      cancel: playStation.cancel,
    });
    rows.sort((a, b) => a.source.localeCompare(b.source));
  }

  return (
    <section className="bs-rip-status" aria-label={tr("抓取速度")}>
      <div className="bs-rip-heading">
        <span>{tr("抓取速度")}</span>
        <span>{summary(rows)}</span>
      </div>
      {rows.length > 0 && (
        <div className="bs-rip-list">
          {rows.map((row) => <RipTask key={row.key} row={row} />)}
        </div>
      )}
    </section>
  );
}
