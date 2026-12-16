import {
  THUMBNAIL_AUTO_MAX_TITLES,
  THUMBNAIL_MAX_ITEMS_PER_BATCH,
  looksLikeUhd,
  thumbnailCapableTitles,
  toThumbnailItem,
} from "./bdrip.ts";
import type { BdSourceKind, BdTitleDto, DiscTitlesDto, TitleThumbnailsRequest } from "./types";

export type ThumbnailBase = Omit<TitleThumbnailsRequest, "items">;
export const THUMBNAIL_IDLE_MS = 1500;
// 实测 12 张约 1.4 MB（含 base64）。小批返回，优先让选中视频可见。
export const THUMBNAIL_LOOKUP_SIZE = 12;

/**
 * CINFO:32 可能只是卷标。再绑定标题分布、分段和大小，切换勾选、重读或命中标题缓存不影响身份。
 * 盘符/路径、媒体、标题、位置由后端另行纳入 SHA-256。无盘片 ID 的物理来源仅在当前列表展示。
 */
export function thumbnailCacheKey(dto: DiscTitlesDto, sourceKind: BdSourceKind): string | null {
  const id = dto.disc.discId?.trim() || null;
  if (!id && (sourceKind === "disc" || sourceKind === "dev")) return null;
  const layout = [...dto.titles].sort((a, b) => a.id - b.id).map((t) => [
    t.id, t.sourceMpls, t.durationSeconds, t.sizeBytes, t.chapters, t.segmentMap,
    t.videoResolution, t.videoCodec, t.videoStreams, t.audioStreams, t.subtitleStreams,
  ]);
  const identity = JSON.stringify([id, dto.disc.name, dto.disc.mediaKind, dto.disc.discType, layout]);
  // FNV-1a 64，不要求 WebUI 运行在可使用 crypto.subtle 的安全上下文中。
  let hash = 0xcbf29ce484222325n;
  for (const byte of new TextEncoder().encode(identity)) {
    hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
  }
  return "list-" + hash.toString(16).padStart(16, "0");
}

export function thumbnailBase(
  dto: DiscTitlesDto, sourceKind: BdSourceKind, drive: string, sourceValue: string,
): ThumbnailBase | null {
  const kind = dto.disc.mediaKind;
  if (kind === "cd" || !dto.titles.length) return null;
  if (sourceKind === "disc" ? !drive || dto.drive !== drive : !sourceValue.trim()) return null;
  const uhd = kind !== "dvd" && (looksLikeUhd(dto.titles) || /uhd|ultra\s*hd|2160|4k/i.test(dto.disc.discType ?? ""));
  return {
    sourceKind,
    ...(sourceKind === "disc" ? { drive } : { path: sourceValue.trim() }),
    mediaKind: kind === "dvd" ? "dvd" : "blu_ray",
    uhd,
    cacheKey: thumbnailCacheKey(dto, sourceKind),
  };
}

/** 即使路径看起来像本地盘，后端也要再检查实际卷类型和重解析点。 */
export function canAutoThumbnail(
  base: ThumbnailBase, dto: DiscTitlesDto, isWebUi: boolean,
): boolean {
  return !isWebUi && !base.uhd && !dto.killUnconfirmed && !dto.salvaged &&
    (base.sourceKind === "file" || base.sourceKind === "iso") &&
    /^[a-z]:[\\/]/i.test(base.path ?? "") && !/(?:^|[\\/])\.\.(?:$|[\\/])/.test(base.path ?? "") &&
    (dto.disc.mediaKind === "blu_ray" || dto.disc.mediaKind === "dvd") &&
    !dto.hk?.attempted && !dto.hk?.downloading && !dto.hk?.failed;
}

/** 勾选优先，同组中先取非疑似假轨、较长的标题，保留原表顺序。 */
export function rankedThumbnailTitles(
  dto: DiscTitlesDto, selected: ReadonlySet<number>, all: boolean,
): BdTitleDto[] {
  return thumbnailCapableTitles(dto.titles, dto.disc.mediaKind).sort((a, b) =>
    (all ? 0 : Number(selected.has(b.id)) - Number(selected.has(a.id))) ||
    Number(!!a.suspectedFake) - Number(!!b.suspectedFake) ||
    (b.durationSeconds ?? 0) - (a.durationSeconds ?? 0) || a.id - b.id,
  );
}

/** 只补缺图。自动队列跳过疑似假轨、时长不明和没有视频的标题，绝不自动做三帧检测。 */
export function missingThumbnailItems(
  ranked: readonly BdTitleDto[], ready: ReadonlySet<number>, mode: "auto" | "quick" | "all",
) {
  const limit = mode === "all" ? THUMBNAIL_MAX_ITEMS_PER_BATCH : THUMBNAIL_AUTO_MAX_TITLES;
  return ranked.filter((title) => !ready.has(title.id) && (mode !== "auto" ||
    (!title.suspectedFake && (title.durationSeconds ?? 0) > 0 && title.videoStreams > 0)))
    .slice(0, limit)
    .map((title) => toThumbnailItem(title));
}
