import type { CaptureOutput, CaptureRecord, CheckedCapture } from "./types.ts";
import { guidedTargets, ripEpisodeTargets } from "./episodeMetadata.ts";
import { isLocalChapterMkv } from "./chapterOcr.ts";
import { tr } from "../i18n/text.ts";

/** Only the daemon knows the eventual destination of a staged capture. */
export function isStagedCapture(directory: string | null | undefined) {
  return /(?:^|[\\/])_incoming(?:[\\/]|$)/i.test(directory ?? "");
}

export function fileName(path: string) {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

export function captureMode(record: CaptureRecord) {
  if (record.origin === "split") return tr("无损拆分");
  return record.mode === "cd" ? tr("音乐 CD") : record.mode === "backup" ? tr("整盘备份") : "MKV";
}

export function captureStatus(record: CaptureRecord) {
  switch (record.outcome) {
    case "success": return tr("已完成");
    case "partial": return tr("部分完成");
    case "cancelled": return tr("已取消");
    default: return tr("失败");
  }
}

export function captureName(record: CaptureRecord) {
  return record.name.trim() || record.edition?.name || (record.destination && fileName(record.destination)) ||
    (record.files.length && fileName(record.files[0].path)) || captureMode(record);
}

/** Only files confirmed by the host for this receipt may inherit a catalog association. */
export function resumeVideos({ record, available }: CheckedCapture) {
  if (record.mode !== "mkv" || !["success", "partial"].includes(record.outcome)) return [];
  const counts = new Map<string, number>();
  const ids = new Map<number, number>();
  for (const file of record.files) {
    counts.set(file.path, (counts.get(file.path) ?? 0) + 1);
    if (file.titleId !== null) ids.set(file.titleId, (ids.get(file.titleId) ?? 0) + 1);
  }
  return record.files.flatMap((file, index) => {
    if (available[index] !== true || !isLocalChapterMkv(file.path) || counts.get(file.path) !== 1) return [];
    const id = file.titleId;
    const known = id != null && ids.get(id) === 1 && record.titleIds.includes(id);
    return [{ ...file, titleId: known ? id : null,
      metadata: known && file.metadata?.titleId === id ? file.metadata : null }];
  });
}

export function restoredTargets(files: CaptureOutput[], record: CaptureRecord | null) {
  if (record?.origin === "split") {
    const slots = new Map(record.files.map((file, index) => [file.path, index]));
    return files.map((file) => ({ path: file.path, fileName: fileName(file.path), slot: slots.get(file.path) ?? null }));
  }
  const rows = ripEpisodeTargets(
    files.map((file) => ({ path: file.path, fileName: fileName(file.path) })),
    new Map(files.map((file) => [file.path, file.titleId == null ? null : { titleId: file.titleId }])),
    (record?.titleIds ?? []).map((titleId) => ({ titleId })),
    !!record && (record.outcome !== "success" || files.length !== record.files.length),
  );
  return guidedTargets(rows, files.flatMap((file) => file.metadata ? [file.metadata] : []));
}

export function datedCapture(value: string, language: string) {
  // Older workers used Unix milliseconds. Do not guess if a timestamp is invalid.
  const date = new Date(/^\d{13}$/.test(value) ? Number(value) : value);
  return Number.isFinite(date.getTime())
    ? date.toLocaleString(language, { dateStyle: "medium", timeStyle: "short" }) : value;
}
