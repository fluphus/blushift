import { tr } from "../i18n/text.ts";
import type { DiscInfoDto, DriveSummary } from "./types";

export type OpticalMediaMode = "video" | "cd" | "ps";
export type PlayStationDisc = NonNullable<DiscInfoDto["playStation"]>;

export const MEDIA_MODES = [
  { id: "video", get label() { return tr("影碟"); } },
  { id: "cd", get label() { return tr("音乐 CD"); } },
  { id: "ps", label: "PlayStation" },
] as const;

export function videoDiscName(disc?: DiscInfoDto | null): string | undefined {
  switch (disc?.kind) {
    case "dvd": return tr("DVD 影碟");
    case "bluRay": return tr("蓝光影碟");
    case "uhdBluRay": return tr("4K 蓝光影碟");
  }
}

export function detectedPlayStation(disc?: DiscInfoDto | null): PlayStationDisc | null {
  if (disc?.kind !== "data") return null;
  const platform = disc.playStation;
  return platform === "ps1" || platform === "ps2" || platform === "ps3" ? platform : null;
}

export function mediaModeFor(
  disc?: DiscInfoDto | null,
  manual?: OpticalMediaMode,
  activeJob?: "cdRip" | "bdRip" | "backup",
): OpticalMediaMode | undefined {
  if (manual) return manual;
  if (activeJob) return activeJob === "cdRip" ? "cd" : "video";
  if (detectedPlayStation(disc)) return "ps";
  if (disc?.kind === "audioCd") return "cd";
  if (videoDiscName(disc)) return "video";
  // 卷标、可读状态和普通数据盘都不能证明是影碟。
  return undefined;
}

/** 枚举只决定是否值得识别。不能凭卷标或容量直接选择媒体页面。 */
export function hasMedia(drive: DriveSummary): boolean {
  return drive.mediaPresent ?? drive.ready;
}

/** 首次打开时优先有盘的光驱，同等条件保留记忆；之后尊重本次会话的选择。 */
export function preferredDrive(
  drives: DriveSummary[], selected: string | null, startup = false,
): string | null {
  const previous = drives.find(({ drive }) => drive === selected);
  if (previous && (!startup || hasMedia(previous))) return previous.drive;
  return (drives.find(hasMedia) ?? previous ?? drives[0])?.drive ?? null;
}
