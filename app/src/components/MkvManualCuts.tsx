import { useId, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, PointerEvent } from "react";
import { tr } from "../i18n/text.ts";
import { formatManualTime, parseManualTime, type ManualSplitStart, type SplitPlanSegment } from "../lib/mkvSplit";

interface Props {
  totalNs: number;
  original: ManualSplitStart[];
  starts: ManualSplitStart[];
  segments: SplitPlanSegment[];
  disabled: boolean;
  onChange: (next: ManualSplitStart[]) => void;
  onPending: (pending: boolean) => void;
}

interface Drag {
  pointerId: number;
  index: number;
  x: number;
  width: number;
  step: number;
  preview: number;
}

const NS_PER_MS = 1_000_000;
const NUDGE_STEPS_MS = [1, 10, 100, 1000];
const UNDO_LIMIT = 30;

/** 时间轴上的标记与下方的精确输入共用同一组边界。拖动只预览，松开时才更新整张输出表。 */
export function MkvManualCuts({ totalNs, original, starts, segments, disabled, onChange, onPending }: Props) {
  const id = useId();
  const serial = useRef(0);
  const rail = useRef<HTMLDivElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const [selectedId, select] = useState<string | null>(starts[1]?.id ?? null);
  const [step, setStep] = useState(100);
  const [draft, setDraft] = useState<string | null>(null);
  const [drag, setDrag] = useState<Drag | null>(null);
  const [hoverNs, setHoverNs] = useState<number | null>(null);
  const [history, setHistory] = useState<{ starts: ManualSplitStart[]; selectedId: string | null }[]>([]);
  const selected = starts.findIndex((start) => start.id === selectedId);
  const cut = starts[selected];
  const changed = original.length !== starts.length ||
    original.some((start, i) => start.id !== starts[i].id || start.startNs !== starts[i].startNs);
  const pending = draft !== null || drag !== null;
  const locked = disabled || pending;
  const before = (index: number) => starts[index - 1].startNs;
  const after = (index: number) => starts[index + 1]?.startNs ?? totalNs;
  const clamp = (index: number, ns: number) => Math.max(before(index) + 1, Math.min(after(index) - 1, ns));
  const originalText = cut ? formatManualTime(cut.startNs) : "";
  const previewNs = drag?.preview ?? (locked ? null : hoverNs);
  const time = draft === null ? null : parseManualTime(draft);
  const error = draft === null ? null
    : time === null ? tr("请输入 HH:MM:SS 或秒数，小数最多 9 位。")
    : time <= 0 || time >= totalNs ? tr("切点须在片头与 {0} 之间。", formatManualTime(totalNs))
    : starts.some((s, i) => i !== selected && s.startNs === time) ? tr("此处已有切点。")
    : cut && clamp(selected, time) !== time
      ? tr("此切点须在 {0} 与 {1} 之间。", formatManualTime(before(selected)), formatManualTime(after(selected)))
      : null;

  // 输入未应用或正在拖动时禁止提交旧范围。换源卸载也要解锁新文件。
  useLayoutEffect(() => {
    onPending(pending);
    return () => onPending(false);
  }, [onPending, pending]);
  useLayoutEffect(() => {
    if (disabled) setDrag(null);
  }, [disabled]);

  function commit(next: ManualSplitStart[], nextId: string | null) {
    if (disabled) return;
    setHistory((previous) => [...previous.slice(1 - UNDO_LIMIT), { starts, selectedId }]);
    select(nextId);
    onChange(next);
  }

  function undo() {
    const previous = history[history.length - 1];
    if (!previous || locked) return;
    setHistory(history.slice(0, -1));
    select(previous.selectedId);
    onChange(previous.starts);
  }

  function move(index: number, ns: number) {
    const startNs = clamp(index, ns);
    if (startNs === starts[index].startNs) return;
    const next = starts.slice();
    next[index] = { ...next[index], startNs };
    commit(next, next[index].id);
  }

  function insert(startNs: number) {
    if (startNs <= 0 || startNs >= totalNs || starts.some((s) => s.startNs === startNs)) return;
    const index = starts.findIndex((s) => s.startNs > startNs);
    const at = index < 0 ? starts.length : index;
    const next = starts.slice();
    const newId = id + "-" + ++serial.current;
    // 在被排除的区间内再切一刀，不能自动恢复其后半段。
    next.splice(at, 0, { id: newId, startNs, included: segments[at - 1].included });
    commit(next, newId);
  }

  function apply() {
    if (disabled || error || time === null) return;
    if (cut) move(selected, time);
    else insert(time);
    setDraft(null);
  }

  function remove(index: number) {
    const next = starts.filter((_, i) => i !== index);
    const nextIndex = Math.min(index, next.length - 1);
    commit(next, nextIndex ? next[nextIndex].id : null);
    // React 提交前焦点移到仍会保留的相邻拖柄，删除唯一切点时移到输入框。
    const adjacent = rail.current?.querySelectorAll<HTMLElement>('[role="slider"]');
    if (nextIndex) (adjacent?.[index] ?? adjacent?.[index - 2])?.focus();
    else input.current?.focus();
  }

  function timeAt(clientX: number) {
    const box = rail.current?.getBoundingClientRect();
    if (!box?.width) return null;
    const ns = Math.round((clientX - box.left) / box.width * totalNs / NS_PER_MS) * NS_PER_MS;
    return ns > 0 && ns < totalNs ? ns : null;
  }

  function handleKey(event: KeyboardEvent<HTMLDivElement>, index: number) {
    if (locked) return;
    const current = starts[index].startNs;
    const delta = step * NS_PER_MS;
    let target: number;
    switch (event.key) {
      case "ArrowLeft": case "ArrowDown": target = current - delta; break;
      case "ArrowRight": case "ArrowUp": target = current + delta; break;
      case "PageDown": target = current - 10 * delta; break;
      case "PageUp": target = current + 10 * delta; break;
      case "Home": target = before(index) + 1; break;
      case "End": target = after(index) - 1; break;
      case "Delete": event.preventDefault(); remove(index); return;
      default: return;
    }
    event.preventDefault();
    move(index, target);
  }

  function beginDrag(event: PointerEvent<HTMLDivElement>, index: number) {
    const width = rail.current?.getBoundingClientRect().width;
    if (locked || !width || event.button !== 0 || !event.isPrimary) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    event.currentTarget.focus({ preventScroll: true });
    setHoverNs(null);
    select(starts[index].id);
    setDrag({
      pointerId: event.pointerId, index, x: event.clientX, width,
      step: event.shiftKey ? step * NS_PER_MS : 0, preview: starts[index].startNs,
    });
  }

  function dragTo(event: PointerEvent<HTMLDivElement>, finish: boolean) {
    if (!drag || drag.pointerId !== event.pointerId || disabled) return;
    const dx = event.clientX - drag.x;
    // 以按下时的精确值为基准，单击不会把原有章点量化到像素或毫秒。
    const delta = drag.step ? Math.round(dx) * drag.step : Math.round(dx / drag.width * totalNs / NS_PER_MS) * NS_PER_MS;
    const preview = clamp(drag.index, starts[drag.index].startNs + delta);
    if (finish) {
      setDrag(null);
      move(drag.index, preview);
    } else if (preview !== drag.preview) {
      setDrag({ ...drag, preview });
    }
  }

  return (
    <div className="mkv-manual" role="group" aria-label={tr("手动切点")}
      onKeyDown={(event) => {
        if (event.nativeEvent.isComposing) return;
        if (event.key === "Escape" && pending) {
          event.preventDefault();
          event.stopPropagation();
          setDraft(null);
          setDrag(null);
        } else if ((event.ctrlKey || event.metaKey) && event.key === "z" &&
          event.target !== input.current && !event.shiftKey && history.length && !locked) {
          event.preventDefault();
          event.stopPropagation();
          undo();
        }
      }}>
      <div ref={rail} className="mkv-manual-rail" data-locked={locked || undefined}
        onPointerMove={(event) => {
          if (!locked && event.pointerType === "mouse") {
            setHoverNs(event.target === event.currentTarget ? timeAt(event.clientX) : null);
          }
        }}
        onPointerLeave={() => setHoverNs(null)}
        onClick={(event) => {
          if (locked || event.target !== event.currentTarget) return;
          const ns = timeAt(event.clientX);
          if (ns !== null) insert(ns);
          setHoverNs(null);
        }}>
        {starts.map(({ id: key, startNs }, i) => {
          if (!i) return null;
          const ns = drag?.index === i ? drag.preview : startNs;
          const label = tr("切点 {0}", i);
          const value = formatManualTime(ns);
          return (
            <div key={key} role="slider" className="mkv-manual-handle"
              aria-label={label} aria-describedby={id + "-help"} title={label + " · " + value}
              aria-valuemin={(before(i) + 1) / 1e9} aria-valuemax={(after(i) - 1) / 1e9}
              aria-valuenow={ns / 1e9} aria-valuetext={value}
              data-selected={selected === i || undefined} data-dragging={drag?.index === i || undefined}
              style={{ left: (ns / totalNs) * 100 + "%" }}
              aria-disabled={disabled || draft !== null} tabIndex={disabled || draft !== null ? -1 : 0}
              onFocus={() => { if (!locked) select(key); }}
              onKeyDown={(event) => handleKey(event, i)}
              onPointerDown={(event) => beginDrag(event, i)}
              onPointerMove={(event) => dragTo(event, false)}
              onPointerUp={(event) => dragTo(event, true)}
              onPointerCancel={(event) => { if (event.pointerId === drag?.pointerId) setDrag(null); }}
              onLostPointerCapture={(event) => { if (event.pointerId === drag?.pointerId) setDrag(null); }}
            />
          );
        })}
      </div>
      <div className="mkv-manual-scale mono" aria-hidden="true">
        <span>{formatManualTime(0)}</span>
        {previewNs !== null && <span className="mkv-manual-preview">{formatManualTime(previewNs)}</span>}
        <span>{formatManualTime(totalNs)}</span>
      </div>
      <div className="mkv-manual-tools">
        <div className="mkv-manual-group">
          {starts.length > 1 && <select className="mkv-manual-picker" value={selectedId ?? ""}
            aria-label={tr("选择切点")} disabled={locked}
            onChange={(event) => select(event.target.value || null)}>
            <option value="">{tr("新增切点")}</option>
            {starts.slice(1).map((start, index) => (
              <option key={start.id} value={start.id} title={formatManualTime(start.startNs)}>{tr("切点 {0}", index + 1)}</option>
            ))}
          </select>}
          <input type="text" ref={input} className="mkv-manual-time mono" spellCheck={false}
            placeholder="HH:MM:SS.fff" aria-label={tr("切点时间")} aria-invalid={!!error}
            aria-describedby={error ? id + "-error" : id + "-help"} disabled={disabled || !!drag}
            value={drag ? formatManualTime(drag.preview) : draft ?? originalText}
            onChange={(event) => setDraft(event.target.value === originalText ? null : event.target.value)}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing || event.key !== "Enter") return;
              event.preventDefault();
              apply();
            }} />
          {(draft !== null || !cut) && (
            <button type="button" className="btn small mkv-manual-apply"
              disabled={disabled || time === null || !!error} onClick={apply}>
              {cut ? tr("应用") : tr("添加切点")}
            </button>
          )}
          {draft !== null && <button type="button" className="btn small ghost" disabled={disabled}
            onClick={() => { setDraft(null); input.current?.focus(); }}>{tr("取消")}</button>}
        </div>
        {cut && draft === null && <div className="mkv-manual-group mkv-manual-nudge">
          <button type="button" className="btn small ghost" disabled={locked || cut.startNs === before(selected) + 1}
            aria-label={tr("切点提前 {0} 毫秒", step)} onClick={() => move(selected, cut.startNs - step * NS_PER_MS)}>−</button>
          <select aria-label={tr("微调步长")} value={step} disabled={locked}
            onChange={(event) => setStep(Number(event.target.value))}>
            {NUDGE_STEPS_MS.map((ms) => <option key={ms} value={ms}>{ms} ms</option>)}
          </select>
          <button type="button" className="btn small ghost" disabled={locked || cut.startNs === after(selected) - 1}
            aria-label={tr("切点延后 {0} 毫秒", step)} onClick={() => move(selected, cut.startNs + step * NS_PER_MS)}>+</button>
          <button type="button" className="btn small ghost mkv-manual-new" disabled={locked}
            onClick={() => { select(null); input.current?.focus(); }}>{tr("新增切点")}</button>
          <button type="button" className="btn small ghost mkv-manual-remove" disabled={locked}
            onClick={() => remove(selected)}>{tr("删除切点")}</button>
        </div>}
        <div className="mkv-manual-group mkv-manual-reset">
          {history.length > 0 && <button type="button" className="btn small ghost mkv-manual-undo"
            disabled={locked} onClick={undo}>{tr("撤销")}</button>}
          {original.length > 1 && <button type="button" className="btn small ghost mkv-manual-restore"
            disabled={locked || !changed} onClick={() => commit(original, original[1].id)}>{tr("恢复原切点")}</button>}
          {starts.length > 1 && <button type="button" className="btn small ghost mkv-manual-clear"
            disabled={locked} onClick={() => {
              commit([segments[0].included ? starts[0] : { id: id + "-" + ++serial.current, startNs: 0, included: true }], null);
              input.current?.focus();
            }}>{tr("从空白开始")}</button>}
        </div>
      </div>
      {error && <span id={id + "-error"} role="alert" className="mkv-manual-error">{error}</span>}
      <span id={id + "-help"} className="mkv-split-note">
        {tr("点击时间轴添加切点，或输入 HH:MM:SS 或秒数（最多 9 位小数）。")}
        {starts.length > 1 && <> {tr("拖动标记调整位置。用方向键或按住 Shift 拖动可按步长微调。")}</>}
      </span>
    </div>
  );
}
