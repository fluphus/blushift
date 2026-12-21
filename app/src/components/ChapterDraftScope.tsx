import { tr } from "../i18n/text.ts";
import { createContext, useContext, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { ChapterNameDraft, ChapterOcrRow } from "../lib/chapterOcr";
import type { ChapterScanDto } from "../lib/types";

type FileOperation = "apply" | "split" | "pick";
const ActiveOperation = createContext<FileOperation | null>(null);
const ReportOperation = createContext<((operation: FileOperation | null) => void) | null>(null);

/** 两个工具共用一个文件。写入、拆分、选文件期间仍可在另一页校对，但不能并发改动文件。 */
export function useChapterFileActivity(operation: FileOperation | null) {
  const current = useContext(ActiveOperation);
  const report = useContext(ReportOperation);
  useLayoutEffect(() => {
    if (!report || !operation) return;
    report(operation);
    return () => report(null);
  }, [operation, report]);
  if (!current || operation) return null;
  if (current === "pick") return tr("正在选择 MKV 文件");
  return current === "split" ? tr("正在拆分此 MKV") : tr("正在向此 MKV 写入章节");
}

const PublishDraft = createContext<((value: ChapterNameDraft | null) => void) | null>(null);
export const ChapterDraft = createContext<ChapterNameDraft | null>(null);

/** 同一结果行（或同一个已有 MKV 工具）内共享未写盘的校对稿。无全局缓存。 */
export function ChapterDraftScope({ children, onActivity }: {
  children: ReactNode;
  onActivity?: (active: boolean) => void;
}) {
  const [draft, publish] = useState<ChapterNameDraft | null>(null);
  const [operation, report] = useState<FileOperation | null>(null);
  const reportRef = useRef(onActivity);
  reportRef.current = onActivity;
  useLayoutEffect(() => {
    reportRef.current?.(operation !== null);
  }, [operation]);
  return (
    <ReportOperation.Provider value={report}>
      <ActiveOperation.Provider value={operation}>
        <PublishDraft.Provider value={publish}>
          <ChapterDraft.Provider value={draft}>{children}</ChapterDraft.Provider>
        </PublishDraft.Provider>
      </ActiveOperation.Provider>
    </ReportOperation.Provider>
  );
}

export function usePublishChapterDraft(mkvPath: string, scan: ChapterScanDto | null, rows: ChapterOcrRow[]) {
  const publish = useContext(PublishDraft);
  useLayoutEffect(() => {
    if (!publish) return;
    publish(scan && mkvPath && rows.length ? { mkvPath, scan, rows } : null);
    return () => publish(null);
  }, [mkvPath, publish, rows, scan]);
}
