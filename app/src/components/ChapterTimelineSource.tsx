import { useLayoutEffect, useState } from "react";
import { tr } from "../i18n/text.ts";
import { isLocalChapterMkv } from "../lib/chapterOcr";

/** 有原盘时保留 MPLS 流程，历史记录和无盘模式直接使用目标文件本身。 */
export function useChapterTimelineSource(
  mkvPath: string, source: string, sourceReason: string | null, sourceScope?: string,
) {
  const [preferEmbedded, selectEmbedded] = useState(false);
  const file = mkvPath.trim();
  const explicitMkv = /\.mkv$/iu.test(source.trim());
  const discAvailable = !explicitMkv && sourceReason === null && !!source.trim();
  const localMkv = isLocalChapterMkv(file);
  const embedded = explicitMkv || (localMkv && (!discAvailable || preferEmbedded));
  const validMkv = localMkv && (!explicitMkv || source.trim() === file);
  // 无盘时已打开内嵌章节，插入光盘后仍留在原时间轴，避免清空当前草稿。
  useLayoutEffect(() => {
    if (validMkv && !discAvailable) selectEmbedded(true);
  }, [discAvailable, validMkv]);
  return {
    embedded,
    canChoose: discAvailable && localMkv,
    selectEmbedded,
    source: embedded ? file : source,
    // 切换光盘不影响已选 MKV 上的校对稿。明确的历史来源仍由父级标识区分。
    sourceScope: embedded && !explicitMkv ? undefined : sourceScope,
    sourceReason: !embedded ? sourceReason : !validMkv ? tr("请选择对应的本机 MKV 文件。")
      : explicitMkv ? sourceReason : null,
  };
}

export function ChapterTimelineSource({ timeline, disabled }: {
  timeline: ReturnType<typeof useChapterTimelineSource>;
  disabled: boolean;
}) {
  if (!timeline.canChoose) {
    return timeline.embedded ? <span className="badge neutral">{tr("MKV 内嵌章节")}</span> : null;
  }
  return (
    <label className="chapter-timeline-source">
      <span>{tr("章节来源")}</span>
      <select value={timeline.embedded ? "mkv" : "mpls"} disabled={disabled}
        data-chapter-action="timeline-source" onChange={(event) => timeline.selectEmbedded(event.target.value === "mkv")}>
        <option value="mpls">{tr("原盘 MPLS")}</option>
        <option value="mkv">{tr("MKV 内嵌章节")}</option>
      </select>
    </label>
  );
}
