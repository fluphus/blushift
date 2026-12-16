/**
 * `probe_environment` 结果归一化：结构化 `ProbeResult[]` 优先，兼容旧 `string[]`。
 *
 * 后端 R20 起返回结构化数组；这里仍保留双形态兼容（契约 §3.2），避免后端回退或
 * 过渡版本直接白屏。未知 id/字段缺失降级为纯文本/warn，不抛异常。
 */

import { labels } from "../i18n/text.ts";
import type { ProbeState } from "./types";

/** 与 `deps/mod.rs::component_display_name()` 保持同步；未知 id 回退为 id 本身。 */
export const COMPONENT_LABELS: Record<string, string> = labels({
  mpv: "mpv",
  mpv_libbluray_j2se: "libbluray-j2se",
  jre8: "Temurin JRE 8",
  makemkv: "MakeMKV",
  makemkv_blues_jar: "MakeMKV blues.jar",
  libmmbd: "libmmbd",
  libredrive_sdf: "LibreDrive/SDF 诊断",
  keydb: "KEYDB",
  webview2: "WebView2 Runtime",
});

/** 后端固定返回顺序（前端展示按此排序；未知 id 排在末尾并保持原顺序）。 */
export const PROBE_ORDER: readonly string[] = [
  "mpv",
  "mpv_libbluray_j2se",
  "jre8",
  "makemkv",
  "makemkv_blues_jar",
  "libmmbd",
  "libredrive_sdf",
  "keydb",
  "webview2",
];

function orderOf(id: string): number {
  const index = PROBE_ORDER.indexOf(id);
  return index === -1 ? PROBE_ORDER.length : index;
}

export type ProbeRow =
  | { kind: "legacy"; key: string; text: string }
  | {
      kind: "structured";
      key: string;
      id: string;
      label: string;
      state: ProbeState;
      version: string | null;
      detail: string;
      path: string | null;
    };

export type ProbeSummary = { total: number; issues: number; structured: boolean };

/** 结构化探测行（`kind: "structured"` 的窄化类型；依赖向导合并卡片时使用）。 */
export type StructuredProbeRow = Extract<ProbeRow, { kind: "structured" }>;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isProbeState(value: unknown): value is ProbeState {
  return value === "ok" || value === "missing" || value === "outdated" || value === "warn";
}

/** 把命令返回的未知数组归一化为可渲染行；非数组返回空数组。 */
export function normalizeProbe(raw: unknown): ProbeRow[] {
  if (!Array.isArray(raw)) return [];
  const rows = raw.map((entry, index): ProbeRow => {
    if (typeof entry === "string") {
      return { kind: "legacy", key: `legacy-${index}`, text: entry };
    }
    if (!isRecord(entry)) {
      return { kind: "legacy", key: `legacy-${index}`, text: String(entry) };
    }
    const id = typeof entry.id === "string" && entry.id.length > 0 ? entry.id : `component-${index}`;
    return {
      kind: "structured",
      // 附加原始下标：后端若异常重复返回同一 id 也不会触发 React key 冲突（R29 Nit）。
      key: `${id}-${index}`,
      id,
      label: COMPONENT_LABELS[id] ?? id,
      state: isProbeState(entry.state) ? entry.state : "warn",
      version: typeof entry.version === "string" && entry.version.length > 0 ? entry.version : null,
      detail: typeof entry.detail === "string" ? entry.detail : "",
      path: typeof entry.path === "string" && entry.path.length > 0 ? entry.path : null,
    };
  });
  // 结构化行按契约固定 id 顺序展示（稳定且符合依赖向导预期）；兼容行保持原顺序。
  return rows
    .map((row, index) => ({ row, index }))
    .sort((left, right) => {
      const leftOrder = left.row.kind === "structured" ? orderOf(left.row.id) : Number.MAX_SAFE_INTEGER;
      const rightOrder = right.row.kind === "structured" ? orderOf(right.row.id) : Number.MAX_SAFE_INTEGER;
      return leftOrder - rightOrder || left.index - right.index;
    })
    .map(({ row }) => row);
}

export function summarizeProbe(probe: ProbeRow[] | null): ProbeSummary {
  let issues = 0;
  let structured = false;
  for (const row of probe ?? []) {
    if (row.kind !== "structured") continue;
    structured = true;
    if (row.state !== "ok") issues += 1;
  }
  return { total: probe?.length ?? 0, issues, structured };
}

/* ─── R87 W-UHD：LibMMBD 可用性（UHD/蓝光 AACS 解密桥）────────────────── */

/**
 * 从应用级 `probe_environment` 结果判断 LibMMBD 是否**已部署且一致**。
 *
 * 语义（与后端 `deps::libmmbd::probe` 对齐）：
 * - `state === "ok"`：`libmmbd64.dll` 已部署到 mpv 目录且与 MakeMKV 源一致 → 可用；
 * - `missing` / `warn` / `outdated`：未找到 MakeMKV、ABI 预检失败、尚未部署/漂移 → **不可用**；
 * - 结果里没有 `libmmbd` 行、`probe` 为 null、或仍是旧版字符串探测 → 返回 `null`
 *   （**无法判断**，UI 只能提示「去依赖页探测/部署」，不得谎称不可用）。
 */
export function libmmbdAvailability(
  probe: ProbeRow[] | null,
): { state: ProbeState; detail: string } | null {
  if (probe === null) return null;
  for (const row of probe) {
    if (row.kind !== "structured" || row.id !== "libmmbd") continue;
    return { state: row.state, detail: row.detail };
  }
  return null;
}


