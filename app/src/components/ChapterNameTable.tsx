import { tr } from "../i18n/text.ts";
import { useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, MouseEvent, PointerEvent, SetStateAction } from "react";
import {
  chapterCandidateSourceLabel, formatChapterTimestamp, hasFixedChapterCandidate,
  isPlaceholderChapterName, moveChapterName, resetChapterRowToCandidate,
  CHAPTER_NAME_MAX_LENGTH, type ChapterOcrRow,
} from "../lib/chapterOcr";

interface Props {
  rows: ChapterOcrRow[];
  embedded?: boolean;
  locked: boolean;
  inputs: Map<number, HTMLInputElement>;
  onFocus: (index: number) => void;
  onBlur: () => void;
  onHistory: (forward: boolean) => void;
  onEdit: (next: SetStateAction<ChapterOcrRow[]>, typing?: number) => void;
}

interface Drag {
  from: number;
  pointer: number;
  x: number;
  y: number;
  dragging: boolean;
}

/** 拖动把手，不拖整行。Tauri 在 Windows 上会拦截原生文件拖放，使用指针捕获。 */
function useNameDrag(rows: ChapterOcrRow[], locked: boolean, move: (from: number, to: number) => void) {
  const table = useRef<HTMLDivElement>(null);
  const session = useRef<Drag | null>(null);
  const frame = useRef(0);
  const ignoreClick = useRef(false);
  const [drag, setDrag] = useState<{ from: number; to?: number } | null>(null);

  function stop() {
    cancelAnimationFrame(frame.current);
    session.current = null;
    setDrag(null);
  }

  useLayoutEffect(() => {
    const cancel = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape" && session.current) {
        event.preventDefault();
        ignoreClick.current = true;
        stop();
      }
    };
    window.addEventListener("keydown", cancel);
    window.addEventListener("blur", stop);
    setDrag(null);
    return () => {
      cancelAnimationFrame(frame.current);
      session.current = null;
      window.removeEventListener("keydown", cancel);
      window.removeEventListener("blur", stop);
    };
  }, [locked, rows]);

  function positionAt(x: number, y: number) {
    const row = document.elementFromPoint(x, y)?.closest<HTMLTableRowElement>("tr[data-position]");
    return row && table.current?.contains(row) ? Number(row.dataset.position) : undefined;
  }

  // 长曲目单靠近滚动区上下沿时继续滚动，直到离开边缘、松手或取消。
  function point(x: number, y: number) {
    const host = table.current;
    const current = session.current;
    if (!host || !current?.dragging) return;
    const rect = host.getBoundingClientRect();
    const top = Math.max(0, rect.top) + (host.querySelector("thead")?.offsetHeight ?? 0);
    const bottom = Math.min(innerHeight, rect.bottom);
    const delta = x < rect.left || x > rect.right || y < top - 28 || y > bottom + 28
      ? 0 : y < top + 22 ? -9 : y > bottom - 22 ? 9 : 0;
    const previous = host.scrollTop;
    host.scrollTop += delta;
    const to = positionAt(x, y);
    setDrag((old) => old?.from === current.from && old.to === to ? old : { from: current.from, to });
    if (host.scrollTop !== previous) frame.current = requestAnimationFrame(() => point(x, y));
  }

  function handle(position: number, startTyping: () => void) {
    return {
      onPointerDown(event: PointerEvent<HTMLButtonElement>) {
        if (!event.isPrimary || event.button !== 0 || locked) return;
        ignoreClick.current = false;
        session.current = { from: position, pointer: event.pointerId, x: event.clientX, y: event.clientY, dragging: false };
        event.currentTarget.setPointerCapture(event.pointerId);
      },
      onPointerMove(event: PointerEvent<HTMLButtonElement>) {
        const current = session.current;
        if (current?.pointer !== event.pointerId) return;
        if (!current.dragging && Math.hypot(event.clientX - current.x, event.clientY - current.y) < 5) return;
        current.dragging = ignoreClick.current = true;
        cancelAnimationFrame(frame.current);
        point(event.clientX, event.clientY);
      },
      onPointerUp(event: PointerEvent<HTMLButtonElement>) {
        const current = session.current;
        if (current?.pointer !== event.pointerId) return;
        const to = current.dragging ? positionAt(event.clientX, event.clientY) : undefined;
        stop();
        if (to !== undefined) move(position, to);
      },
      onLostPointerCapture: stop,
      onPointerCancel: stop,
      onClick(event: MouseEvent<HTMLButtonElement>) {
        if (!ignoreClick.current || event.detail === 0) startTyping();
        ignoreClick.current = false;
      },
    };
  }
  return { table, drag, handle };
}

export function ChapterNameTable({ rows, embedded, locked, inputs, onFocus, onBlur, onHistory, onEdit }: Props) {
  const active = rows.filter((row) => !row.exclusion);
  const [jump, setJump] = useState<{ from: number; value: string } | null>(null);
  const [announcement, setAnnouncement] = useState("");
  const canMove = active.length > 1 && !locked;
  const { table, drag, handle } = useNameDrag(rows, locked, move);
  const positions = new Map(active.map((row, index) => [row.index, index]));
  const destination = jump && /^\d+$/u.test(jump.value) ? Number(jump.value) - 1 : -1;
  const valid = destination >= 0 && destination < active.length;

  useLayoutEffect(() => { setJump(null); }, [rows, locked]);

  function focusName(position: number, selectAll = false) {
    const input = inputs.get(active[position]?.index);
    if (!input) return;
    input.focus({ preventScroll: true });
    input.scrollIntoView({ block: "nearest" });
    if (selectAll) input.select();
  }

  function move(from: number, to: number) {
    if (!canMove || !active[from] || !active[to]) return;
    setJump(null);
    if (from !== to) {
      onEdit(moveChapterName(rows, from, to));
      setAnnouncement(tr("已把第 {0} 个名称移到第 {1} 章", from + 1, to + 1));
    }
    focusName(to);
  }

  function step(event: KeyboardEvent<HTMLElement>, position: number) {
    if (event.nativeEvent.isComposing || !event.altKey) return;
    if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
    event.preventDefault();
    move(position, position + (event.key === "ArrowUp" ? -1 : 1));
  }

  function update(row: ChapterOcrRow, next: ChapterOcrRow, typing = false) {
    onEdit((current) => current.map((item) => item.index === row.index ? next : item),
      typing ? row.index : undefined);
  }

  return (
    <>
      {active.length > 1 && (
        <div className="chapter-move-tip" role="status">
          {jump ? tr("输入 1 到 {0}，按 Enter 移动名称，Esc 取消。", active.length)
            : drag ? drag.to == null ? tr("松开取消移动") : tr("移到第 {0} 章 · {1}", drag.to + 1, formatChapterTimestamp(active[drag.to].startNs))
            : tr("拖动编号调整名称，或点击编号移到指定章。时间点固定。")}
        </div>
      )}
      <span className="visually-hidden" role="status">{announcement}</span>
      <div className="chapter-ocr-table-wrap" ref={table} onKeyDown={(event) => {
        if (locked || jump || event.nativeEvent.isComposing || event.altKey || !(event.ctrlKey || event.metaKey)) return;
        const key = event.key.toLowerCase();
        if (key !== "z" && key !== "y") return;
        event.preventDefault();
        onHistory(key === "y" || event.shiftKey);
      }}>
        <table className="chapter-ocr-table">
          <thead>
            <tr>
              <th scope="col">{tr("序号")}</th>
              <th scope="col">{tr("开始时间")}</th>
              <th scope="col">{tr("章节名称")}</th>
              <th scope="col">{tr("状态")}</th>
              <th scope="col">{tr("操作")}</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => {
              const status = row.exclusion ? "excluded" : row.padded ? "padded" : row.edited ? "edited" : "ready";
              const position = positions.get(row.index);
              const ordinal = position === undefined ? null : position + 1;
              const time = formatChapterTimestamp(row.startNs);
              return (
                <tr key={row.startNs} data-row-status={status} data-chapter-row={row.index + 1}
                  data-position={position}
                  data-moving={position !== undefined && drag?.from === position || undefined}
                  data-target={position !== undefined && drag?.to === position && drag.from !== position
                    ? (drag.from < position ? "after" : "before") : undefined}
                  title={row.exclusion === "endMarker"
                    ? tr("疑似末尾结束标记（距片尾不足 2 秒，已自动排除，可点击恢复）")
                    : row.exclusion === "manual" ? tr("手动排除") : undefined}>
                  <td className="chapter-ocr-index">
                    {position === undefined ? "—" : jump?.from === position ? (
                      <input className="chapter-move-number" type="text" inputMode="numeric"
                        aria-label={tr("移到第几章")} aria-invalid={!valid} value={jump.value}
                        autoFocus onFocus={(event) => event.currentTarget.select()}
                        onChange={(event) => setJump({ from: position, value: event.target.value })}
                        onBlur={() => setJump(null)}
                        onKeyDown={(event) => {
                          if (event.nativeEvent.isComposing) return;
                          if (event.key === "Escape") {
                            event.preventDefault();
                            setJump(null);
                            focusName(position);
                          } else if (event.key === "Enter") {
                            event.preventDefault();
                            if (valid) move(position, destination);
                          }
                        }} />
                    ) : (
                      <button type="button" className="chapter-name-handle"
                        title={tr("拖动或点击编号移位，也可用 Alt + ↑ / ↓")}
                        aria-label={tr("移动第 {0} 章名称", ordinal)} disabled={!canMove}
                        aria-keyshortcuts="Alt+ArrowUp Alt+ArrowDown"
                        onKeyDown={(event) => step(event, position)}
                        {...handle(position, () => setJump({ from: position, value: String(ordinal) }))}>
                        <svg width="8" height="14" viewBox="0 0 8 14" fill="currentColor" aria-hidden="true">
                          <path d="M1 1h2v2H1zm4 0h2v2H5zM1 6h2v2H1zm4 0h2v2H5zM1 11h2v2H1zm4 0h2v2H5z" />
                        </svg>
                        {ordinal}
                      </button>
                    )}
                  </td>
                  <td className="chapter-ocr-time" title={embedded ? tr("MKV 第 {0} 章", row.index + 1) : tr("原盘第 {0} 章", row.index + 1)}>{time}</td>
                  <td>
                    <input
                      ref={(element) => {
                        if (element) inputs.set(row.index, element);
                        else inputs.delete(row.index);
                      }}
                      className={"chapter-ocr-input" + (row.exclusion ? " excluded" : "")}
                      type="text" value={row.name} maxLength={CHAPTER_NAME_MAX_LENGTH} spellCheck={false}
                      disabled={locked || row.exclusion !== null}
                      aria-label={ordinal === null ? tr("已排除 · {0}", time) : tr("第 {0} 章名称", ordinal)}
                      data-chapter-row-input={row.index}
                      onFocus={() => onFocus(row.index)} onBlur={onBlur}
                      onChange={(event) => {
                        const name = event.target.value;
                        update(row, { ...row, name, edited: true, padded: !name.trim() || isPlaceholderChapterName(name) }, true);
                      }}
                      onKeyDown={(event) => {
                        if (position === undefined || event.nativeEvent.isComposing) return;
                        step(event, position);
                        if (event.key === "Enter") {
                          event.preventDefault();
                          focusName((position + 1) % active.length, true);
                        }
                      }}
                    />
                  </td>
                  <td className="chapter-ocr-status">
                    {status === "excluded" ? tr("已排除") : status === "edited" ? tr("已改") : status === "padded" ? tr("待核对")
                      : hasFixedChapterCandidate(row) ? chapterCandidateSourceLabel(row.candidateSource) : tr("已识别")}
                  </td>
                  <td className="chapter-ocr-row-actions">
                    {row.edited && !row.exclusion && (
                      <button type="button" className="btn small ghost chapter-name-reset" disabled={locked}
                        aria-label={tr("恢复第 {0} 章原名", ordinal)} title={tr("恢复原值 · {0}", row.candidateName ?? tr("默认名"))}
                        onClick={() => update(row, resetChapterRowToCandidate(row))}>
                        <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor"
                          strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                          <path d="M6 2 2.5 5.5 6 9M3 5.5h6.5a4 4 0 1 1 0 8H7"/>
                        </svg>
                      </button>
                    )}
                    <button type="button" className="btn small ghost" disabled={locked}
                      title={row.exclusion ? tr("恢复此行") : tr("排除此章，写入时跳过这个时间点，可随时恢复")}
                      onClick={() => update(row, { ...row, exclusion: row.exclusion ? null : "manual" })}>
                      {row.exclusion ? tr("恢复行") : tr("排除")}
                    </button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </>
  );
}
