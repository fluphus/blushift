import { useCallback, useState, type SetStateAction } from "react";
import { renumberDefaultNames, type ChapterOcrRow } from "../lib/chapterOcr";
import type { ChapterMenuOrder } from "../lib/types";

interface PageLayout {
  menuOrder: ChapterMenuOrder;
  pageStart: number;
}

interface Frame extends PageLayout {
  rows: ChapterOcrRow[];
}

interface Draft {
  present: Frame;
  past: Frame[];
  future: Frame[];
  typing?: number;
}

const MAX_EDITS = 40;
const DEFAULT_LAYOUT: PageLayout = { menuOrder: "row-ltr", pageStart: 0 };

/** 本地校对历史。连续输入算一次编辑，切换时间轴或重新识别不跨页撤销。 */
export function useChapterEdits() {
  const [draft, setDraft] = useState<Draft>({ present: { rows: [], ...DEFAULT_LAYOUT }, past: [], future: [] });

  const loadRows = useCallback((rows: ChapterOcrRow[], layout: PageLayout = DEFAULT_LAYOUT) => {
    setDraft({ present: { rows: renumberDefaultNames(rows), ...layout }, past: [], future: [] });
  }, []);
  // 排序和本页起始章与名称组成同一个历史快照，撤销时一起还原。
  const editRows = useCallback((change: SetStateAction<ChapterOcrRow[]>, typing?: number, layout?: PageLayout) => {
    setDraft((current) => {
      const rows = typeof change === "function" ? change(current.present.rows) : change;
      if (!layout && rows === current.present.rows) return current;
      const continuation = typing !== undefined && current.typing === typing;
      const past = continuation ? current.past : [...current.past, current.present].slice(-MAX_EDITS);
      return { present: { ...current.present, ...layout, rows: renumberDefaultNames(rows) }, past, future: [], typing };
    });
  }, []);
  const finishTyping = useCallback(() => {
    setDraft((previous) => previous.typing === undefined ? previous : { ...previous, typing: undefined });
  }, []);
  const undo = useCallback(() => {
    setDraft((current) => {
      const present = current.past[current.past.length - 1];
      if (!present) return current;
      return { present, past: current.past.slice(0, -1), future: [...current.future, current.present] };
    });
  }, []);
  const redo = useCallback(() => {
    setDraft((current) => {
      const present = current.future[current.future.length - 1];
      if (!present) return current;
      return { present, past: [...current.past, current.present], future: current.future.slice(0, -1) };
    });
  }, []);

  return { ...draft.present, editRows, loadRows, finishTyping,
    canUndo: draft.past.length > 0, canRedo: draft.future.length > 0, undo, redo };
}
