import { tr } from "../i18n/text.ts";
import { DISC_KIND_LABELS, formatDriveBadge } from "../lib/format";
import { detectedPlayStation, hasMedia, mediaModeFor } from "../lib/opticalMedia";
import type { DiscInfoDto, DriveLeaseDto, DriveSummary } from "../lib/types";
import { MediaIcon } from "./MediaStart";

interface DriveButtonProps {
  drive: DriveSummary;
  selected: boolean;
  media?: DiscInfoDto;
  probing: boolean;
  activity?: Pick<DriveLeaseDto, "kindLabel" | "percent">;
  onSelect: () => void;
  navigation?: boolean;
  failed?: boolean;
  manual?: boolean;
}

export function DriveButton({
  drive, selected, media, probing, activity, onSelect, navigation, failed, manual,
}: DriveButtonProps) {
  const known = media?.driveLetter === drive.drive ? media : null;
  const platform = detectedPlayStation(known);
  const kind = platform?.toUpperCase() ?? (known && DISC_KIND_LABELS[known.kind]);
  const volume = known?.label || drive.label;
  const label = volume || kind || (drive.mediaPresent === false ? tr("无盘") : drive.ready ? tr("未命名光盘") : tr("未读取到卷标"));
  let status = volume ? kind : null;
  if (!known && (volume || hasMedia(drive)) && !manual) status = tr("待识别");
  if (probing) status = tr("识别中…");
  if (activity) {
    status = activity.kindLabel + (activity.percent === null ? "" : ` ${Math.round(activity.percent)}%`);
  }

  if (navigation) {
    const mode = mediaModeFor(known);
    const device = formatDriveBadge(drive.drive);
    const name = device.replace(/^\/dev\//, "");
    // 手动选页不改变光盘的实际识别结果。
    let description = activity && activity.percent != null ? `${Math.round(activity.percent)}%` : status;
    if (!activity && !probing) {
      if (platform) description = platform.toUpperCase();
      else if (mode === "cd") description = tr("音乐 CD");
      else if (mode === "video") {
        description = known?.kind === "dvd" ? "DVD" : known?.kind === "uhdBluRay" ? tr("4K 蓝光") : tr("蓝光");
      }
      else if (known?.kind === "blankMedia") description = tr("空白盘");
      else if (known || failed) description = manual ? null : tr("未识别");
      else if (drive.mediaPresent === false) description = tr("无盘");
    }
    return (
      <button type="button" className={selected ? "bs-nav-item is-active" : "bs-nav-item"}
        aria-current={selected ? "page" : undefined} data-drive={drive.drive}
        title={[device, volume, activity ? status : description].filter(Boolean).join(" · ")} onClick={onSelect}>
        <MediaIcon kind={mode ?? "video"} />
        <span className="bs-nav-text">{name}</span>
        {description && <span className="drive-brief">{description}</span>}
      </button>
    );
  }

  return (
    <button
      type="button"
      className={selected ? "bs-bay-slot is-active" : "bs-bay-slot"}
      aria-pressed={selected}
      title={volume || undefined}
      onClick={onSelect}
    >
      <span className="bs-bay-letter">{formatDriveBadge(drive.drive)}</span>
      <span className="bs-bay-info">
        <span className="bs-bay-label">{label}</span>
        {status && <span className={activity || probing ? "bs-bay-status is-busy" : "bs-bay-status"}>{status}</span>}
      </span>
    </button>
  );
}
