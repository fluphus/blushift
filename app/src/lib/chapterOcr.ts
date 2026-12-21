/**
 * 章节名 OCR 纯函数层：引擎选择 / 目标标题候选 / 默认建议 / 合并编辑 / 时间格式 / 错误提示。
 *
 * 设计约束：
 * - **纯函数**：无 React / 无 IPC / 无运行时依赖，可用 `node app/src/lib/chapterOcr.test.ts` 直接单测；
 * - **用户显式触发**：抓取结果表每个 `.mkv` 行各自「章节名 OCR」按钮；**删除**单最长主轨作为
 *   启用门槛的启发式（动画多集/OVA 多短标题时最长主轨会误判），任何 `sourceMpls != null`
 *   且 `chapters > 1` 的标题都可选；
 * - **OCR 引擎可选**：`auto`（Paddle 可用则优先，否则 Windows）/`windows`/`paddle`；
 *   模型下载**只在用户点击时**发生（本模块只做状态文案与大小格式化，绝不触发安装）；
 * - **按产物绑定**：结果行按抓取任务记录或 MakeMKV 输出名关联标题与 MPLS。
 *   仅凭标题名、勾选状态或时长得出的建议需由用户选定；
 * - **时间只认扫描结果**：本模块只透传 `chapter_scan.chapters[].startNs`，绝不从菜单文案/用户输入
 *   推断时间（`formatChapterTimestamp` 只做展示格式化）；
 * - **手动纠错永不丢**：重新 OCR 时 `mergeChapterRowsWithOcr` 保留 `edited=true` 的章节名。
 *
 * 名称来源 = 内嵌名称、盘表、OCR 候选或用户编辑；时间来源 = MPLS 或 MKV；两者在写入前只在
 * `buildChapterApplyPayload` 合并，不在 UI 状态里互相覆盖。
 */

import { labels, tr } from "../i18n/text.ts";
import { MKV_SERVER_TOOL_HINTS } from "./mkvTools.ts";
import type {
  BdRipOutputDto,
  BdSourceKind,
  BdTitleAttemptDto,
  BdTitleDto,
  ChapterApplyInputDto,
  ChapterCandidateDto,
  ChapterMarkDto,
  ChapterMenuOrder,
  ChapterOcrDto,
  ChapterOcrEngine,
  ChapterScanDto,
  DiscGuideMatch,
  PaddleOcrStatusDto,
} from "./types";

export const CHAPTER_MENU_ORDERS = [
  { value: "row-ltr", get label() { return tr("逐行 · 每行从左到右"); } },
  { value: "row-rtl", get label() { return tr("逐行 · 每行从右到左"); } },
  { value: "column-ltr", get label() { return tr("逐列 · 从左列开始，列内从上到下"); } },
  { value: "column-rtl", get label() { return tr("逐列 · 从右列开始，列内从上到下"); } },
] as const;

/** Only unnumbered pages can be offset. AI provides visual order, without OCR coordinates. */
export function menuSequenceSize(dto: ChapterOcrDto, order: ChapterMenuOrder): number {
  if (dto.readingOrder === "numbered") return 0;
  if (dto.readingOrder === "sequence") return dto.candidates.length;
  return dto.layout?.orders[order].length ?? 0;
}

export function orderedOcrCandidates(
  dto: ChapterOcrDto,
  order: ChapterMenuOrder,
  firstIndex = 0,
): ChapterCandidateDto[] {
  if (dto.readingOrder === "sequence") {
    return dto.candidates.map((entry, offset) => ({ ...entry, index: firstIndex + offset }));
  }
  const layout = dto.layout;
  if (!layout || dto.readingOrder === "numbered" || dto.candidates.some((item) => item.label !== null)) {
    return dto.candidates;
  }
  const indices = layout.orders[order];
  return dto.candidates.map((slot, index) => {
    const cell = layout.cells[indices[index - firstIndex]];
    if (cell) return { ...cell, index: slot.index };
    if (slot.padded) return slot;
    return {
      index: slot.index, name: fallbackChapterName(slot.index), source: "fallback", label: null,
      lineText: null, x: 0, y: 0, width: 0, height: 0, padded: true,
    };
  });
}

/* ─── OCR 语言 ───────────────────────────────────────────────────────────── */

/** 后端 `SUPPORTED_LANGUAGES` 对应的 UI 选项（顺序与后端一致）。 */
export const CHAPTER_OCR_LANGUAGES = [
  { value: "en-US", get label() { return tr("英语"); } },
  { value: "ja", get label() { return tr("日语"); } },
  { value: "zh-Hans-CN", get label() { return tr("简体中文"); } },
  { value: "zh-Hant-HK", get label() { return tr("繁体中文"); } },
] as const;

export type ChapterOcrLanguage = (typeof CHAPTER_OCR_LANGUAGES)[number]["value"];

/** 默认英文（菜单标题/章节名多为英文；与后端 `DEFAULT_LANGUAGE` 一致）。 */
export const DEFAULT_CHAPTER_OCR_LANGUAGE: ChapterOcrLanguage = "en-US";

export function isChapterOcrLanguage(value: string): value is ChapterOcrLanguage {
  return CHAPTER_OCR_LANGUAGES.some((item) => item.value === value);
}

/** 语言标签（未知值原样返回，便于展示后端回显的自定义值）。 */
export function chapterOcrLanguageLabel(value: string): string {
  const item = CHAPTER_OCR_LANGUAGES.find((entry) => entry.value === value);
  return item ? tr("{0}（{1}）", item.label, item.value) : value;
}

/* ─── OCR 引擎选择（auto / windows / paddle）─────────────────────────────── */

/** 引擎下拉选项（顺序 = 推荐顺序；`auto` 为默认）。 */
export const CHAPTER_OCR_ENGINES = [
  {
    value: "auto",
    get label() { return tr("自动（推荐）"); },
    get hint() { return tr("Paddle 模型已安装则优先使用增强 OCR，否则使用 Windows OCR（不会自动下载）"); },
  },
  {
    value: "windows",
    get label() { return tr("Windows OCR（内置）"); },
    get hint() { return tr("只使用 Windows 内置 OCR；所选语言包必须已安装"); },
  },
  {
    value: "paddle",
    get label() { return tr("PaddleOCR 增强（PP-OCRv6）"); },
    get hint() { return tr("仅使用 PaddleOCR 增强（多语种自动识别）；模型缺失时会提示错误。"); },
  },
] as const satisfies ReadonlyArray<{
  value: ChapterOcrEngine;
  label: string;
  hint: string;
}>;

/** 默认引擎：自动（Paddle 可用则优先，否则 Windows；开箱即用、不联网）。 */
export const DEFAULT_CHAPTER_OCR_ENGINE: ChapterOcrEngine = "auto";

export function isChapterOcrEngine(value: string): value is ChapterOcrEngine {
  return CHAPTER_OCR_ENGINES.some((item) => item.value === value);
}

/** 引擎标签（未知值原样返回，便于展示后端回显）。 */
export function chapterOcrEngineLabel(value: string): string {
  return CHAPTER_OCR_ENGINES.find((item) => item.value === value)?.label ?? value;
}

/** 引擎一句话说明（未知值返回 `null`）。 */
export function chapterOcrEngineHint(value: string): string | null {
  return CHAPTER_OCR_ENGINES.find((item) => item.value === value)?.hint ?? null;
}

/** Paddle 模型状态类别（由只读状态 DTO 归并，UI 只按类别出文案）。 */
export type PaddleOcrAvailability =
  | "ready"
  | "not-compiled"
  | "missing"
  | "partial"
  | "invalid"
  | "override-invalid"
  | "unknown";

/** `chapter_ocr_engine_status` 的 UI 归并结果。 */
export interface PaddleOcrStatusSummary {
  availability: PaddleOcrAvailability;
  /** 4 个模型文件是否就绪（原样透传 `available`）。 */
  available: boolean;
  /** 状态徽标文案（已就绪 / 未安装 / 缺文件 / 文件损坏 / 覆盖配置无效 / 未查询）。 */
  statusLabel: string;
  /** 状态说明（可操作中文；不含后端 `detail` 原文）。 */
  statusDetail: string;
  /** 是否显示「下载增强 OCR」按钮（`override` 生效时后端禁用安装 → 不显示）。 */
  canInstall: boolean;
  /** auto 是否会使用 Paddle（= available）。 */
  usedByAuto: boolean;
  /** 缺失 + 损坏的文件数。 */
  problemFileCount: number;
}

/** 后端 `source` → 中文来源说明。 */
export function paddleOcrSourceLabel(source: string, windows = true): string {
  switch (source) {
    case "override":
      return tr("环境变量 BLUSHIFT_PADDLEOCR_MODELS 覆盖");
    case "user":
      return windows ? "%LOCALAPPDATA%\\Blushift\\deps\\paddleocr" : tr("用户数据目录 Blushift/deps/paddleocr");
    case "portable":
      return windows ? tr("便携目录 data\\deps\\paddleocr") : tr("便携目录 data/deps/paddleocr");
    default:
      return source.trim() === "" ? tr("未知来源") : source;
  }
}

/**
 * 二进制单位字节格式化（与后端 `human_bytes` 一致：≥1 MiB → `29.7 MiB`，否则 `512 B`）。
 *
 * 非法/负数按 `未知` 处理；仅用于模型大小展示，不参与任何逻辑判断。
 */
export function formatPaddleBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return tr("未知");
  if (bytes < 1024 * 1024) return `${Math.round(bytes)} B`;
  const mib = bytes / (1024 * 1024);
  return `${mib.toFixed(1)} MiB`;
}

/** 十进制 MB 取整（与产品文案「约 31 MB」一致：31,191,354 B → 31）。 */
export function paddleDownloadApproxMegabytes(bytes: number): number {
  if (!Number.isFinite(bytes) || bytes <= 0) return 0;
  return Math.max(1, Math.round(bytes / 1_000_000));
}

/**
 * 「下载增强 OCR」按钮文案（大小来自状态 DTO 的 `expectedDownloadBytes`）。
 *
 * 无有效大小时退化为「下载增强 OCR」，绝不伪造 31 MB。
 */
export function paddleDownloadButtonLabel(expectedDownloadBytes: number): string {
  const megabytes = paddleDownloadApproxMegabytes(expectedDownloadBytes);
  return megabytes > 0 ? tr("下载增强 OCR（约 {0} MB）", megabytes) : tr("下载增强 OCR");
}

/** 模型大小摘要：`29.7 MiB（31,191,354 字节）`。 */
export function describePaddleBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return tr("未知");
  return tr("{0}（{1} 字节）", formatPaddleBytes(bytes), Math.round(bytes).toLocaleString("en-US"));
}

/**
 * 只读引擎状态 → UI 归并文案（不联网、不安装；`null` = 尚未查询/查询失败）。
 *
 * 区分「未安装」「缺文件」「文件损坏」「覆盖配置无效」：覆盖生效时后端**禁止安装**，
 * 因此 `canInstall=false`，只提示修正/移除环境变量。
 */
export function summarizePaddleOcrStatus(
  status: PaddleOcrStatusDto | null,
): PaddleOcrStatusSummary {
  if (status === null) {
    return {
      availability: "unknown",
      available: false,
      statusLabel: tr("未查询"),
      statusDetail: tr("尚未查询 PaddleOCR 模型状态。"),
      canInstall: false,
      usedByAuto: false,
      problemFileCount: 0,
    };
  }
  const missing = status.missingFiles.length;
  const invalid = status.invalidFiles.length;
  const problemFileCount = missing + invalid;
  const totalFiles = status.files.length > 0 ? status.files.length : 4;
  const override = status.source === "override";
  if (status.compiledIn === false) {
    return {
      availability: "not-compiled",
      available: false,
      statusLabel: tr("此构建未包含增强 OCR"),
      statusDetail: tr("当前构建不含 PaddleOCR 推理引擎。请使用包含 OCR 的构建，或仅读取时间并手动填写。"),
      canInstall: false,
      usedByAuto: false,
      problemFileCount: 0,
    };
  }
  if (status.available) {
    return {
      availability: "ready",
      available: true,
      statusLabel: tr("已就绪"),
      statusDetail: tr("PaddleOCR {0} 模型已就绪（{1}，已安装 {2}）：自动模式会优先使用增强 OCR。", status.version, paddleOcrSourceLabel(
        status.source, status.windowsOcrSupported,
      ), formatPaddleBytes(status.installedBytes)),
      canInstall: false,
      usedByAuto: true,
      problemFileCount: 0,
    };
  }
  if (override) {
    return {
      availability: "override-invalid",
      available: false,
      statusLabel: tr("覆盖配置无效"),
      statusDetail: tr("环境变量指向的模型目录不完整/无效（缺失 {0}，损坏 {1}）：覆盖生效时自动安装被禁用；请修正或移除 BLUSHIFT_PADDLEOCR_MODELS 后重试。", missing, invalid),
      canInstall: false,
      usedByAuto: false,
      problemFileCount,
    };
  }
  const availability: PaddleOcrAvailability =
    missing > 0 && invalid > 0
      ? "partial"
      : invalid > 0
        ? "invalid"
        : missing > 0
          ? status.installedBytes > 0
            ? "partial"
            : "missing"
          : "missing";
  const statusLabel =
    availability === "invalid"
      ? tr("文件损坏")
      : availability === "partial"
        ? missing > 0
          ? tr("缺文件")
          : tr("文件损坏")
        : tr("未安装");
  const installHint = tr("点击「{0}」后才会联网下载，不会自动安装。", paddleDownloadButtonLabel(
    status.expectedDownloadBytes,
  ));
  const statusDetail =
    problemFileCount === 0
      ? tr("模型状态异常，请刷新状态；{0}", installHint)
      : tr("{0}/{1} 个模型文件{2}（预计下载 {3}）；{4}", problemFileCount, totalFiles, invalid > 0 ? tr("缺失或校验失败") : tr("缺失"), describePaddleBytes(
          status.expectedDownloadBytes,
        ), installHint);
  return {
    availability,
    available: false,
    statusLabel,
    statusDetail,
    canInstall: true,
    usedByAuto: false,
    problemFileCount,
  };
}

/** 当前引擎选择 → 本次识别的实际走向说明（auto 依赖只读状态）。 */
export interface ChapterOcrEnginePlan {
  /** 原样传给后端的 `engine` 参数。 */
  engine: ChapterOcrEngine;
  /** 本次识别预期使用什么引擎（auto 时说明依据）。 */
  detail: string;
  /** 选择与状态冲突时的明确警告（不阻止操作，只如实说明后果）。 */
  warning: string | null;
}

/**
 * 引擎选择 + 只读状态 → 本次识别走向文案。
 *
 * - `auto`：Paddle 就绪 → 优先 Paddle；未安装 → Windows（不自动下载）；运行期失败由后端
 *   回退 Windows 并写 warning；
 * - `paddle`：模型缺失时**明确报错不静默换引擎**，因此提前给出可操作警告；
 * - `windows`：只走内置 OCR。
 */
export function planChapterOcrEngine(
  engine: ChapterOcrEngine,
  status: PaddleOcrStatusDto | null,
): ChapterOcrEnginePlan {
  const summary = summarizePaddleOcrStatus(status);
  if (status?.windowsOcrSupported === false) {
    if (engine === "windows") {
      return { engine, detail: tr("主机不是 Windows。"), warning: tr("此主机不支持 Windows OCR，请改用 PaddleOCR 或手动填写。") };
    }
    if (!summary.available) {
      return { engine, detail: tr("此主机只能使用 PaddleOCR。"), warning: summary.statusDetail };
    }
    return { engine, detail: tr("PaddleOCR 会自动识别日语、英语和中文。"), warning: null };
  }
  if (summary.availability === "not-compiled" && engine !== "windows") {
    return engine === "auto"
      ? { engine, detail: tr("自动：此构建仅使用 Windows OCR。"), warning: null }
      : { engine, detail: summary.statusLabel, warning: summary.statusDetail };
  }
  if (engine === "windows") {
    return {
      engine,
      detail: tr("本次识别使用 Windows 内置 OCR（下方「OCR 语言」决定语言包）。"),
      warning: null,
    };
  }
  if (engine === "paddle") {
    if (summary.available) {
      return {
        engine,
        detail:
          tr("本次识别使用 PaddleOCR PP-OCRv6 增强（多语种自动识别，无需 Windows 语言包）。"),
        warning: null,
      };
    }
    return {
      engine,
      detail: tr("PaddleOCR 增强：模型未就绪时不会自动换引擎。"),
      warning:
        tr("PaddleOCR 模型未安装或不完整，识别将失败。请先下载增强模型，或将引擎切换为「自动」或「Windows OCR」。"),
    };
  }
  if (status === null) {
    return {
      engine,
      detail: tr("自动：根据本地模型状态自动选择引擎（正在读取状态）。"),
      warning: null,
    };
  }
  if (summary.available) {
    return {
      engine,
      detail:
        tr("自动：Paddle 模型已就绪，将优先使用 PaddleOCR 增强；若运行失败会自动回退 Windows OCR 并提示。"),
      warning: null,
    };
  }
  if (summary.availability === "override-invalid") {
    return {
      engine,
      detail: tr("自动：指定目录的模型不可用，本次将使用 Windows OCR。"),
      warning:
        tr("环境变量 BLUSHIFT_PADDLEOCR_MODELS 指向的模型无效：自动模式将使用 Windows OCR；如需增强 OCR 请修正/移除该环境变量。"),
    };
  }
  return {
    engine,
    detail:
      tr("自动：Paddle 模型未安装，本次将使用 Windows OCR（可点击上方按钮下载增强模型）。"),
    warning: null,
  };
}

/**
 * 语言下拉的当前作用说明（Paddle 为多语种自动识别，`language` 仅影响 Windows 路径）。
 *
 * @returns `appliesNow` = 本次识别中语言选择是否真正生效（auto + Paddle 就绪时为 false）。
 */
export function describeChapterOcrLanguageUsage(
  engine: ChapterOcrEngine,
  status: PaddleOcrStatusDto | null,
): { appliesNow: boolean; note: string } {
  const paddleReady = status !== null && status.available;
  if (status?.windowsOcrSupported === false) {
    return {
      appliesNow: false,
      note: tr("PaddleOCR 自动识别日语、英语和中文，无需选择语言包。"),
    };
  }
  if (engine === "windows") {
    return {
      appliesNow: true,
      note: tr("Windows OCR 使用所选语言包：语言包缺失会返回 [OCR_LANGUAGE_UNAVAILABLE]。"),
    };
  }
  if (engine === "paddle") {
    return {
      appliesNow: false,
      note: tr("PaddleOCR PP-OCRv6 为 50 语种自动识别，语言选择不生效（无需 Windows 语言包）；仅切回 Windows/回退时使用。"),
    };
  }
  if (status === null) {
    return {
      appliesNow: false,
      note: tr("语言选择仅对 Windows OCR 生效；PaddleOCR 为多语种自动识别（尚未查询状态）。"),
    };
  }
  if (paddleReady) {
    return {
      appliesNow: false,
      note: tr("自动模式下本次将使用 PaddleOCR（多语种自动识别），仅在回退到 Windows OCR 时使用下方语言设置。"),
    };
  }
  return {
    appliesNow: true,
    note: tr("自动模式下 Paddle 未安装，本次将使用 Windows OCR 与所选语言包。"),
  };
}

/** 实际生效引擎的展示名（`paddle` / `windows`；未知值原样返回）。 */
export function chapterOcrResultEngineLabel(engine: string): string {
  if (engine === "ai") return tr("AI 视觉模型");
  if (engine === "paddle") return tr("PaddleOCR 增强（PP-OCRv6）");
  if (engine === "windows") return tr("Windows OCR（内置）");
  return engine.trim() === "" ? tr("未知引擎") : engine;
}

/** 识别结果引擎说明行：`实际引擎：PaddleOCR 增强（PP-OCRv6） · <engineDetail>`。 */
export function chapterOcrEngineResultDetail(
  result: Pick<ChapterOcrDto, "engine" | "engineDetail">,
): string {
  const detail = result.engineDetail.trim();
  return detail === ""
    ? tr("实际引擎：{0}", chapterOcrResultEngineLabel(result.engine))
    : tr("实际引擎：{0} · {1}", chapterOcrResultEngineLabel(result.engine), detail);
}

/** A warning from an older engine stays visible without guessing its meaning from prose. */
export function chapterWarnings(result: Pick<ChapterOcrDto, "engine" | "fallback" | "warnings"> | null) {
  const warnings = result?.warnings ?? [];
  const fallback = result?.fallback;
  if (result?.engine !== "windows" || fallback?.from !== "paddle" ||
      !Number.isInteger(fallback.warningIndex) || fallback.warningIndex < 0 ||
      fallback.warningIndex >= warnings.length) {
    return { fallback: null, warnings };
  }
  return {
    fallback: { code: fallback.code, detail: warnings[fallback.warningIndex] },
    warnings: warnings.filter((_, i) => i !== fallback.warningIndex),
  };
}

/** 安装结果摘要（成功 toast/内联文案；失败由错误映射处理）。 */
export function describePaddleInstallResult(result: {
  version: string;
  modelDir: string;
  bytes: number;
  elapsedMs: number;
}): string {
  const seconds = Math.max(0, Math.round(result.elapsedMs / 1000));
  return tr("PaddleOCR {0} 模型安装完成：{1} → {2}（耗时 {3} 秒）。", result.version, formatPaddleBytes(
    result.bytes,
  ), result.modelDir, seconds);
}

/* ─── `.mkv` 产物 ───────────────────────────────────────────────────────── */

/** 是否为 `.mkv` 输出（大小写不敏感；按文件名或完整路径兜底）。 */
export function isMkvOutput(output: BdRipOutputDto): boolean {
  return (
    output.fileName.toLowerCase().endsWith(".mkv") ||
    output.path.toLowerCase().endsWith(".mkv")
  );
}

/** 结果中的 `.mkv` 产物路径（保持后端输出顺序）。 */
export function chapterMkvOutputs(outputs: readonly BdRipOutputDto[]): string[] {
  return outputs.filter(isMkvOutput).map((output) => output.path);
}

/* ─── 目标标题候选（任何 sourceMpls + chapters>1 都可选）────────────────── */

/**
 * 标题是否能作为章节名 OCR 的目标。
 *
 * **只要求** `sourceMpls != null` 且 `chapters > 1`（MPLS 时间可读、有可命名的章节）；
 * **不再**要求「恰好勾选 1 个」或「标题表中最长」——动画 BD 多集 / OVA 多短标题下
 * 最长主轨启发式会误判，改为结果表每行按钮 + 卡内下拉显式选择。
 */
export function isChapterOcrTargetTitle(title: BdTitleDto): boolean {
  return typeof title.sourceMpls === "number" && Number.isInteger(title.sourceMpls) &&
    title.sourceMpls >= 0 && title.sourceMpls <= 99_999 && title.chapters !== null && title.chapters > 1;
}

/** 目标标题候选（保持标题表顺序；空列表 = 无候选）。 */
export function chapterOcrTargetTitles(titles: readonly BdTitleDto[] | null): BdTitleDto[] {
  if (titles === null) return [];
  return titles.filter(isChapterOcrTargetTitle);
}

/** 标题源 playlist 展示（与 `bdrip.titleMplsLabel` 一致；本模块保持零依赖）。 */
export function chapterTitleMplsLabel(title: BdTitleDto): string {
  if (title.sourceMplsRaw !== null && title.sourceMplsRaw !== "") return title.sourceMplsRaw;
  if (title.sourceMpls !== null) return `${String(title.sourceMpls).padStart(5, "0")}.mpls`;
  return tr("未知");
}

/** 目标下拉选项文案：`#2 · 2:00:00 · 12 章 · 00800.mpls · 片名`。 */
export function chapterTitleOptionLabel(title: BdTitleDto): string {
  const chapters = title.chapters === null ? tr("? 章") : tr("{0} 章", title.chapters);
  const name = title.name?.trim() ?? "";
  const suffix = name === "" ? "" : ` · ${name}`;
  return `#${title.id} · ${title.durationLabel} · ${chapters} · ${chapterTitleMplsLabel(title)}${suffix}`;
}

/**
 * 无候选时的明确原因（`null` = 有候选，可选择）。
 *
 * 区分「还没探测标题列表」/「列表为空」/「都不满足 sourceMpls+chapters>1」，
 * 便于用户知道下一步该做什么，而不是看到一张无法解释的禁用卡。
 */
export function describeChapterOcrTargetsUnavailable(
  titles: readonly BdTitleDto[] | null,
): string | null {
  if (titles === null) {
    return tr("尚未读取视频列表，请先点击「读取视频列表」，再选择目标标题。");
  }
  if (titles.length === 0) {
    return tr("标题列表为空，请重新读取后再选择目标标题。");
  }
  if (chapterOcrTargetTitles(titles).length > 0) return null;
  return tr("没有可命名的章节标题：目标标题需同时包含播放列表（MPLS）且章节数大于 1。");
}

function mkvNameStem(value: string): string {
  const file = value.split(/[\\/]/u).pop() ?? "";
  return file.trim().replace(/\.mkv$/iu, "").toLowerCase();
}

function titlesWithOutputName(titles: readonly BdTitleDto[], mkvPath: string): BdTitleDto[] {
  const stem = mkvNameStem(mkvPath);
  return stem === "" ? [] : titles.filter((title) => mkvNameStem(title.outputName ?? "") === stem);
}

/** 按完整词匹配标题名供用户核对，例如 EP1 与 EP10 属于不同词。 */
function matchMkvByTitleName(
  titles: readonly BdTitleDto[],
  mkvPath: string,
): BdTitleDto | null {
  const words = (value: string) => value.toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim();
  const filename = ` ${words(mkvNameStem(mkvPath))} `;
  const matches = titles.filter((title) => {
    const name = words(title.name ?? "");
    return name.replace(/ /gu, "").length >= 3 && filename.includes(` ${name} `);
  });
  return matches.length === 1 ? matches[0] : null;
}

/** 优先唯一的 MakeMKV 输出名，其次返回唯一的标题名建议。 */
export function matchTitleForMkvFileName(
  titles: readonly BdTitleDto[],
  mkvPath: string,
): BdTitleDto | null {
  const exact = titlesWithOutputName(titles, mkvPath);
  if (exact.length > 0) return exact.length === 1 ? exact[0] : null;
  return matchMkvByTitleName(titles, mkvPath);
}

/** 建议来源（用于 UI 说明默认值的由来；保留旧字段以兼容既有调用方）。 */
export type ChapterOcrTargetSuggestionSource = "selected" | "only" | "filename" | "longest";

/** 建议的稳定原因（新 UI 据此区分精确匹配与猜测）。 */
export type ChapterOcrTargetSuggestionReason =
  | "matched_mkv"
  | "only_candidate"
  | "single_selected"
  | "longest";

/** 建议可信度：`exact` = 唯一输出名，`selected` = 用户单选，`guess` = 仍需核对。 */
export type ChapterOcrTargetSuggestionConfidence = "exact" | "selected" | "guess";

export interface ChapterOcrTargetSuggestion {
  title: BdTitleDto | null;
  /** 兼容旧 UI 的粗粒度来源（`chapterOcrSuggestionLabel` 使用）。 */
  source: ChapterOcrTargetSuggestionSource | null;
  reason: ChapterOcrTargetSuggestionReason | null;
  confidence: ChapterOcrTargetSuggestionConfidence | null;
  /** 建议需要用户核对并选定对应的标题。 */
  needsConfirm: boolean;
}

/** 用于提示用户确认仅供参考的建议。 */
export const CHAPTER_OCR_TARGET_NEEDS_CONFIRM_TEXT =
  "请核对 MKV 对应的标题和播放列表。";

export interface ChapterOcrTargetSuggestionInput {
  /** 当前标题表（`null` = 尚未探测）。 */
  titles: readonly BdTitleDto[] | null;
  /** 当前勾选的标题（只用于默认建议，不限制下拉可选范围）。 */
  selected: ReadonlySet<number>;
  /** 当前 MKV 行绑定的产物路径（用于文件名匹配建议）。 */
  mkvPath: string;
}

/** 候选中最长标题（`durationSeconds` 缺失的排后；全部缺失时取首个候选）。 */
function pickLongestTargetTitle(titles: readonly BdTitleDto[]): BdTitleDto | null {
  let best: BdTitleDto | null = null;
  let bestDuration = Number.NEGATIVE_INFINITY;
  for (const title of titles) {
    const duration = title.durationSeconds;
    if (duration === null || !Number.isFinite(duration)) continue;
    if (duration > bestDuration) {
      best = title;
      bestDuration = duration;
    }
  }
  return best ?? titles[0] ?? null;
}

/**
 * 章节 OCR 目标标题的**默认建议**（仅预填下拉初值，用户可改）。
 *
 * 优先级（关键：文件名匹配必须早于「只勾选 1 个」，否则单选会覆盖逐集匹配）：
 * 1. 唯一 `outputName` 精确匹配（`matched_mkv` / `exact`）；
 * 2. 唯一无歧义标题名匹配（`matched_mkv` / `guess`）；
 * 3. 只有 1 个候选（`only_candidate` / `guess`）；
 * 4. 恰好勾选 1 个候选标题（`single_selected` / `selected`）；
 * 5. 最长候选（`longest` / `guess`）。
 */
export function suggestChapterOcrTarget(
  input: ChapterOcrTargetSuggestionInput,
): ChapterOcrTargetSuggestion {
  const none: ChapterOcrTargetSuggestion = {
    title: null,
    source: null,
    reason: null,
    confidence: null,
    needsConfirm: false,
  };
  const candidates = chapterOcrTargetTitles(input.titles);
  if (candidates.length === 0) return none;

  const all = input.titles ?? [];
  const exact = titlesWithOutputName(all, input.mkvPath);
  const matched = exact.length === 0
    ? matchMkvByTitleName(all, input.mkvPath)
    : exact.length === 1 ? exact[0] : null;
  if (matched !== null && isChapterOcrTargetTitle(matched)) {
    return {
      title: matched,
      source: "filename",
      reason: "matched_mkv",
      confidence: exact.length === 1 ? "exact" : "guess",
      needsConfirm: exact.length !== 1,
    };
  }
  if (candidates.length === 1) {
    return {
      title: candidates[0],
      source: "only",
      reason: "only_candidate",
      confidence: "guess",
      needsConfirm: true,
    };
  }
  if (input.selected.size === 1) {
    const selectedId = input.selected.values().next().value as number;
    const selected = candidates.find((title) => title.id === selectedId);
    if (selected !== undefined) {
      return {
        title: selected,
        source: "selected",
        reason: "single_selected",
        confidence: "selected",
        needsConfirm: true,
      };
    }
  }
  return {
    title: pickLongestTargetTitle(candidates),
    source: "longest",
    reason: "longest",
    confidence: "guess",
    needsConfirm: true,
  };
}

/** 默认建议来源的中文说明（`null` = 无建议）。 */
export function chapterOcrSuggestionLabel(
  source: ChapterOcrTargetSuggestionSource | null,
): string | null {
  switch (source) {
    case "selected":
      return tr("当前仅勾选 1 个标题");
    case "only":
      return tr("当前只有 1 个可命名章节的标题");
    case "filename":
      return tr("依据 MKV 文件名");
    case "longest":
      return tr("建议核对最长标题");
    default:
      return null;
  }
}

/* ─── MKV 结果行 → 章节 OCR（每行独立绑定目标）────────────────────────── */

/** 抓取结果表中的一个 `.mkv` 行 → 章节名 OCR 绑定信息。 */
export interface ChapterOcrTitleBinding {
  titleId: number;
  sourceMpls: number | null;
}

export interface ChapterOcrMkvRow {
  /** 写入目标（该行产物完整路径）。 */
  mkvPath: string;
  /** 展示用文件名。 */
  mkvFileName: string;
  /** 已关联的标题。缺少播放列表或标题数据时仍保留已知标题 id。 */
  target: ChapterOcrTitleBinding | null;
}

export interface ChapterOcrMkvRowsInput {
  outputs: readonly BdRipOutputDto[];
  titles: readonly BdTitleDto[] | null;
  titleAttempts?: readonly Pick<BdTitleAttemptDto, "titleId" | "status">[];
}

/**
 * 单产物可通过唯一成功的标题记录绑定。多产物用 MakeMKV 报告的唯一输出名关联，
 * 同时检查已成功的标题范围。当前勾选项和结果数组顺序都无法确定产物归属。
 */
export function chapterOcrMkvRows(input: ChapterOcrMkvRowsInput): ChapterOcrMkvRow[] {
  const outputs = input.outputs.filter(isMkvOutput);
  const titles = input.titles ?? [];
  const attempts = input.titleAttempts ?? [];
  const successful = attempts.filter((attempt) => attempt.status === "success");
  const hasExplicitAttempts = attempts.length > 0 && attempts.every((item) => item.titleId !== null);
  const singleTitleId = outputs.length === 1 && successful.length === 1
    ? successful[0].titleId
    : null;
  const outputNameCounts = new Map<string, number>();
  for (const output of outputs) {
    const stem = mkvNameStem(output.path);
    outputNameCounts.set(stem, (outputNameCounts.get(stem) ?? 0) + 1);
  }
  return outputs.map((output) => {
    const matches = titlesWithOutputName(titles, output.path);
    const match = matches.length === 1 && outputNameCounts.get(mkvNameStem(output.path)) === 1
      ? matches[0]
      : null;
    const matchedId = match !== null &&
      (!hasExplicitAttempts || successful.some((attempt) => attempt.titleId === match.id))
      ? match.id
      : null;
    const id = singleTitleId ?? matchedId;
    return {
      mkvPath: output.path,
      mkvFileName: output.fileName,
      target: id === null ? null : {
        titleId: id,
        sourceMpls: titles.find((title) => title.id === id)?.sourceMpls ?? null,
      },
    };
  });
}

/* ─── 章节扫描来源（盘符 / ISO / BDMV）──────────────────────────────────── */

export interface ChapterScanSourceResolution {
  /** 传给 `chapter_scan` 的来源（盘符 `F`/`F:`、ISO 路径或 BDMV 目录）。 */
  source: string;
  supported: boolean;
  /** 不支持/未填写时的中文原因。 */
  reason: string | null;
}

export interface ChapterScanSourceInput {
  sourceKind: BdSourceKind;
  /** 物理光驱盘符（不含冒号，如 `F`）。 */
  drive: string;
  /** 非光盘来源：ISO 镜像 / BDMV 目录绝对路径。 */
  sourceValue: string;
  /** 浏览器桥要求 Windows 盘符写成绝对根路径。 */
  webUi?: boolean;
}

/**
 * 把抓取页来源映射为 `chapter_scan` 的 source：`disc → drive`，`iso/file → 原路径`。
 *
 * - `disc`：盘符（`F`/`F:`）由后端解析 `BDMV\PLAYLIST`；
 * - `iso`：蓝光 ISO 绝对路径（后端只读 UDF 解析，不映射盘符）；
 * - `file`：BDMV / `BDMV\PLAYLIST` 目录绝对路径；
 * - `dev`：OS 设备名（`\\.\F:`/`/dev/sr0`）不在章节扫描支持范围，明确禁用（不猜测）。
 */
export function resolveChapterScanSource(
  input: ChapterScanSourceInput,
): ChapterScanSourceResolution {
  const device = input.sourceKind === "disc" ? input.drive : input.sourceValue;
  const linuxDrive = /^(?:dev:)?(?:\/dev\/)?(sr\d+)$/iu.exec(device.trim());
  if ((input.sourceKind === "disc" || input.sourceKind === "dev") && linuxDrive !== null) {
    return {
      source: "",
      supported: false,
      reason: tr("请在运行 Blushift 的主机上以只读方式挂载 /dev/{0}，切换到 BDMV / 目录来源并填写含 BDMV/PLAYLIST 的挂载路径（如 /mnt/bluray）。然后在「已有 MKV 后期工具」的「菜单章节命名」中选择已抓取的 MKV。", linuxDrive[1].toLowerCase()),
    };
  }
  if (input.sourceKind === "disc") {
    const drive = input.drive.trim().replace(/:(?:[\\/])?$/u, "");
    if (drive === "") {
      return { source: "", supported: false, reason: tr("未选择物理光驱，请先选择光驱。") };
    }
    return { source: input.webUi ? `${drive}:\\` : drive, supported: true, reason: null };
  }
  if (input.sourceKind === "dev") {
    return {
      source: "",
      supported: false,
      reason: tr("章节命名暂不支持 OS 设备路径（dev）来源，请改用盘符、ISO 或 BDMV 文件夹。"),
    };
  }
  const source = input.sourceValue.trim();
  if (source === "") {
    return {
      source: "",
      supported: false,
      reason:
        input.sourceKind === "iso"
          ? tr("未填写 ISO 路径，请先选择蓝光 ISO。")
          : tr("未填写 BDMV 目录路径，请先选择 BDMV / PLAYLIST 目录。"),
    };
  }
  return { source, supported: true, reason: null };
}

/* ─── OCR 候选 → 可编辑行（保留手动修改 / 软排除 / 多页合并）──────────────── */

/**
 * 章节名 OCR 表格中的一行（时间来自扫描结果，名称可编辑）。
 *
 * 行**永不因排除而删除/重排**：`exclusion` 只是软排除（写入与批量粘贴均保留排除状态），
 * 保证用户的手动修改和章节时间不会因为删除行而错位。
 */
export interface ChapterOcrRow {
  /** 0 基章节序号（`chapter_scan.chapters[].index`；仅展示，不用于跨次对齐）。 */
  index: number;
  /** 章节起点（ns，来自扫描结果；跨次合并按它对齐）。 */
  startNs: number;
  /** 章节时长（ns，来自扫描结果；仅展示）。 */
  durationNs: number;
  /** 当前章节名（OCR 候选或用户编辑，已 trim）。 */
  name: string;
  /** 用户是否手动改过该名称（重新 OCR 时保留）。 */
  edited: boolean;
  /** 当前时间点的原始候选名（`null` = 无候选，使用 Chapter N 兜底）。 */
  candidateName: string | null;
  /** 候选来源包括 `embedded` / `disc_guide` / OCR 引擎标记 / `fallback` / `null`。 */
  candidateSource: string | null;
  /** OCR 识别到的章节号（诊断；`null` = 未识别到）。 */
  candidateLabel: number | null;
  /** 当前名称是否仍是 `Chapter N` 兜底/本页未提供真实名称 → UI 琥珀「待核对」。 */
  padded: boolean;
  /** Null keeps this time slot. Only automatic end markers reopen on a later OCR match. */
  exclusion: "manual" | "endMarker" | null;
}

/** 片尾结束标记判定阈值：距片尾不足 2 秒。 */
export const TRAILING_END_MARK_THRESHOLD_NS = 2_000_000_000;

/** 章节名长度上限（与组件输入框 `maxLength` 一致）。 */
export const CHAPTER_NAME_MAX_LENGTH = 120;
const hasControlChars = (name: string): boolean => /[\u0000-\u001f\u007f]/.test(name);

/** 「Chapter N」兜底名（1 基，与后端 fallback 一致）。 */
export function fallbackChapterName(index: number): string {
  return `Chapter ${index + 1}`;
}

/** 名称是否为 `Chapter N` 兜底/占位（UI「待核对」与占位提醒共用）。 */
export function isPlaceholderChapterName(name: string): boolean {
  return /^Chapter\s+\d+$/i.test(name.trim());
}

function findCandidate(
  candidates: readonly ChapterCandidateDto[],
  index: number,
): ChapterCandidateDto | undefined {
  return candidates.find((candidate) => candidate.index === index);
}

interface CandidateRowFields {
  name: string;
  candidateName: string | null;
  candidateSource: string | null;
  candidateLabel: number | null;
  padded: boolean;
}

/** 把本次候选转换为行字段；候选缺失/`padded`/空名都视为「本页没有真实名称」。 */
function candidateRowFields(
  candidate: ChapterCandidateDto | undefined,
  index: number,
): CandidateRowFields {
  const candidateName = candidate?.name.trim() || null;
  const padded = candidateName === null || candidate?.padded === true || candidate?.source === "fallback";
  return {
    name: padded ? fallbackChapterName(index) : candidateName,
    candidateName: padded ? null : candidateName,
    candidateSource: candidate?.source ?? null,
    candidateLabel: candidate?.label ?? null,
    padded,
  };
}

/**
 * 片尾是否疑似「结束标记」章节（仅末尾、距片尾 ≤ 2s、且本页没有真实名称）。
 *
 * 演唱会/现场盘最后一章常是 0.5s 的 stop mark；保留会写入一个空名尾章，
 * 因此默认软排除（可随时恢复，不删除、不影响其它行）。
 */
function shouldExcludeTrailingEndMark(input: {
  position: number;
  chaptersLength: number;
  chapter: ChapterMarkDto;
  totalDurationNs: number | undefined;
  padded: boolean;
}): boolean {
  if (!input.padded) return false;
  if (input.chaptersLength <= 1) return false;
  if (input.position !== input.chaptersLength - 1) return false;
  const total = input.totalDurationNs;
  if (typeof total !== "number" || !Number.isFinite(total) || total <= 0) return false;
  if (total < input.chapter.startNs) return false;
  return total - input.chapter.startNs <= TRAILING_END_MARK_THRESHOLD_NS;
}

/** 按 `startNs` 建立上一次行的索引（**不按可变的 index**）。 */
function indexRowsByStartNs(rows: readonly ChapterOcrRow[] | undefined): Map<number, ChapterOcrRow> {
  const map = new Map<number, ChapterOcrRow>();
  for (const row of rows ?? []) {
    if (!map.has(row.startNs)) map.set(row.startNs, row);
  }
  return map;
}

export interface MergeChapterRowsInput {
  /** 扫描章节（顺序即行顺序）。 */
  chapters: readonly ChapterMarkDto[];
  /** 仅从已校验的 MKV 时间轴传入，保留空项。 */
  embeddedNames?: readonly string[];
  /** 本次 OCR 候选（按 `index` 对齐）。 */
  candidates: readonly ChapterCandidateDto[];
  /** 上一次的行（用于保留手动修改；省略 = 首次 OCR）。 */
  previous?: readonly ChapterOcrRow[];
  /** 播放列表总时长（ns；用于片尾结束标记判定；省略 = 不自动排除）。 */
  totalDurationNs?: number;
}

/**
 * 按扫描得到的章节数生成/更新可编辑行。
 *
 * 兼容两种调用方式（旧对象式 / 新位置参数式）：
 * - `mergeChapterRowsWithOcr({ chapters, candidates, previous, totalDurationNs })`
 * - `mergeChapterRowsWithOcr(chapters, candidates, previous, totalDurationNs)`
 *
 * 规则：
 * - 行数/时间永远以本次 `chapters` 为准；`previous` **按 `startNs` 对齐**（不是 index）；
 * - `edited=true` 的行保留用户名称（即使行被软排除/恢复）；
 * - 多页菜单：上一页已识别（`!padded`）、本页该章缺失或只有 `Chapter N` 时保留上一页名称；
 * - 片尾结束标记（首次构建、末尾、距片尾 ≤ 2s、本页无真实名称）自动软排除；
 * - 新鲜真实名称会自动解除「末尾标记」自动排除；手动排除始终保持。
 */
export function mergeChapterRowsWithOcr(
  input: MergeChapterRowsInput,
): ChapterOcrRow[];
export function mergeChapterRowsWithOcr(
  chapters: readonly ChapterMarkDto[],
  candidates: readonly ChapterCandidateDto[],
  previous?: readonly ChapterOcrRow[],
  totalDurationNs?: number,
): ChapterOcrRow[];
export function mergeChapterRowsWithOcr(
  inputOrChapters: MergeChapterRowsInput | readonly ChapterMarkDto[],
  candidatesArg?: readonly ChapterCandidateDto[],
  previousArg?: readonly ChapterOcrRow[],
  totalDurationNsArg?: number,
): ChapterOcrRow[] {
  const input: MergeChapterRowsInput = Array.isArray(inputOrChapters)
    ? {
        chapters: inputOrChapters as readonly ChapterMarkDto[],
        candidates: candidatesArg ?? [],
        previous: previousArg,
        totalDurationNs: totalDurationNsArg,
      }
    : (inputOrChapters as MergeChapterRowsInput);
  const previousByStart = indexRowsByStartNs(input.previous);
  const chaptersLength = input.chapters.length;

  return input.chapters.map((chapter, position) => {
    const index = chapter.index;
    const candidate = findCandidate(input.candidates, index);
    const previous = previousByStart.get(chapter.startNs);
    const embedded = input.embeddedNames?.length === chaptersLength
      ? input.embeddedNames[position]?.trim() : "";
    const incoming: CandidateRowFields = embedded
      ? { name: embedded, candidateName: embedded, candidateSource: "embedded", candidateLabel: null, padded: false }
      : candidateRowFields(candidate, index);
    const base = {
      index,
      startNs: chapter.startNs,
      durationNs: chapter.durationNs,
    };

    // 保留已采用的盘表名、内嵌名，连同原位的恢复值。手改或拖动后的名称也不会被重识覆盖。
    if (previous && hasFixedChapterCandidate(previous) &&
        (previous.edited || previous.candidateSource === "disc_guide" || !input.embeddedNames)) {
      return { ...previous, ...base };
    }

    /* 1. 手动修改永远保留（按 startNs 对齐，不受行号/软排除影响）。 */
    if (previous?.edited) {
      const reviewCandidate = incoming.padded ? previous : incoming;
      return {
        ...base,
        name: previous.name,
        edited: true,
        candidateName: reviewCandidate.candidateName,
        candidateSource: reviewCandidate.candidateSource,
        candidateLabel: reviewCandidate.candidateLabel,
        padded: previous.name.trim() === "" || isPlaceholderChapterName(previous.name),
        exclusion: previous.exclusion,
      };
    }

    /*
     * 2. 多页菜单合并：上一页已识别（非兜底），本页没有该章或只给兜底名
     *    （例如第 1 页识别 1–6，第 2 页只识别 7–12 并把 1–6 补成 Chapter N）。
     *    此时保留上一页的真实名称，而不是被本页的兜底名覆盖。
     */
    if (previous !== undefined && !previous.padded && incoming.padded && previous.candidateSource !== "embedded") {
      return {
        ...previous,
        ...base,
      };
    }

    /* 3. 采用本页结果；保留软排除状态。 */
    let exclusion = previous?.exclusion ?? null;
    if (exclusion === "endMarker" && !incoming.padded) exclusion = null;
    if (
      previous === undefined &&
      shouldExcludeTrailingEndMark({
        position,
        chaptersLength,
        chapter,
        totalDurationNs: input.totalDurationNs,
        padded: incoming.padded,
      })
    ) {
      exclusion = "endMarker";
    }

    return {
      ...base,
      name: incoming.name,
      edited: false,
      candidateName: incoming.candidateName,
      candidateSource: incoming.candidateSource,
      candidateLabel: incoming.candidateLabel,
      padded: incoming.padded,
      exclusion,
    };
  });
}

/** 便捷入口：`chapter_scan` + `chapter_ocr` DTO → 可编辑行（含片尾标记判定）。 */
export function buildChapterOcrRows(
  scan: ChapterScanDto,
  ocr: ChapterOcrDto,
  previous?: readonly ChapterOcrRow[],
): ChapterOcrRow[] {
  return mergeChapterRowsWithOcr({
    chapters: scan.chapters,
    embeddedNames: scan.timestampSource === "mkv" ? scan.embeddedNames : undefined,
    candidates: ocr.candidates,
    previous,
    totalDurationNs: scan.totalDurationNs,
  });
}

/** 旧名兼容：`buildChapterOcrRows` 的同义入口。 */
export function buildChapterRowsFromScanAndOcr(
  scan: ChapterScanDto,
  ocr: ChapterOcrDto,
  previous?: readonly ChapterOcrRow[],
): ChapterOcrRow[] {
  return buildChapterOcrRows(scan, ocr, previous);
}

/**
 * **手动模式**：保留 MKV 内嵌名称，未命名章节生成 `Chapter N` 行（不需要 mpv/OCR）。
 *
 * 已校对和已识别的名称按 `startNs` 保留，新增章节用占位名。
 */
export function buildManualChapterRows(
  scan: ChapterScanDto,
  previousRows?: readonly ChapterOcrRow[],
): ChapterOcrRow[] {
  return mergeChapterRowsWithOcr({
    chapters: scan.chapters,
    embeddedNames: scan.timestampSource === "mkv" ? scan.embeddedNames : undefined,
    candidates: [],
    previous: previousRows,
    totalDurationNs: scan.totalDurationNs,
  });
}

/** 只接受主机本地绝对路径。相对文件、URL、UNC 及设备路径不作为内嵌时间轴。 */
export function isLocalChapterMkv(source: string): boolean {
  const path = source.trim();
  return /^(?:[A-Za-z]:[\\/]|\/(?![\\/]))/u.test(path) && /[\\/][^\\/]+\.mkv$/iu.test(path) &&
    !hasControlChars(path) && !path.split(/[\\/]/u).includes("..");
}

/** 盘表按原始章号对应，排除项、未命名项和结束标记都占据原位。 */
export function hasOrderedChapterMarks(scan: ChapterScanDto): boolean {
  if (!Number.isSafeInteger(scan.totalDurationNs) || scan.totalDurationNs <= 0) return false;
  return scan.chapters.every((mark, index, marks) =>
    mark?.index === index && Number.isSafeInteger(mark.startNs) && mark.startNs >= 0 && mark.startNs <= scan.totalDurationNs &&
    (index === 0 || mark.startNs > marks[index - 1].startNs));
}

/** 命名和拆分使用相同来源校验。用户指定了播放列表时不可回退到最长标题。 */
export function isChapterScanFor(scan: ChapterScanDto, source: string, mplsId: number | string | null): boolean {
  const path = source.trim();
  if (!path || scan.source !== path) return false;
  if (/\.mkv$/iu.test(path)) {
    return isLocalChapterMkv(path) && mplsId === null && scan.timestampSource === "mkv" &&
      scan.playlistId === null && scan.playlistPath === path &&
      Array.isArray(scan.playitems) && scan.playitems.length === 0 && Array.isArray(scan.chapters) &&
      hasOrderedChapterMarks(scan) &&
      scan.chapters.every((mark, i, marks) => Number.isSafeInteger(mark.durationNs) && mark.durationNs > 0 &&
        mark.durationNs <= (marks[i + 1]?.startNs ?? scan.totalDurationNs) - mark.startNs) &&
      Array.isArray(scan.embeddedNames) && scan.embeddedNames.length === scan.chapters.length &&
      scan.embeddedNames.every((name) => typeof name === "string");
  }
  return scan.timestampSource === "mpls" && !/\.mkv$/iu.test(scan.playlistPath) &&
    (mplsId === null || scan.playlistId === String(mplsId).padStart(5, "0"));
}

export function sameChapterTimeline(left: ChapterScanDto, right: ChapterScanDto): boolean {
  return left.source === right.source && left.timestampSource === right.timestampSource &&
    isChapterScanFor(left, left.source, null) && isChapterScanFor(right, right.source, null) &&
    left.playlistId === right.playlistId && left.playlistPath === right.playlistPath &&
    left.totalDurationNs === right.totalDurationNs && left.chapters.length === right.chapters.length &&
    left.chapters.every(({ index, startNs, durationNs }, i) => index === right.chapters[i].index &&
      startNs === right.chapters[i].startNs && durationNs === right.chapters[i].durationNs);
}

export function hasFixedChapterCandidate(row: ChapterOcrRow): boolean {
  return row.candidateSource === "embedded" || row.candidateSource === "disc_guide";
}

/** 父级只传单标题匹配。手动切到其它标题或换文件后不沿用原盘表。 */
export function chapterGuideForTarget(
  guide: DiscGuideMatch | null | undefined, titleId: number | null | undefined,
): DiscGuideMatch | null {
  return guide && Array.isArray(guide.chapterNames) && typeof guide.name === "string" &&
    Number.isSafeInteger(guide.titleId) && guide.titleId >= 0 &&
    (titleId === undefined || guide.titleId === titleId) ? guide : null;
}

/** 只填尚未编辑的默认空位。先验证整条时间轴，再按原位取名，空项绝不前移。 */
export function fillChapterGuideNames(
  scan: ChapterScanDto, rows: ChapterOcrRow[], names: readonly string[],
): { rows: ChapterOcrRow[]; count: number; aligned: boolean } {
  const aligned = names.length > 0 && names.length === scan.chapters.length &&
    rows.length === scan.chapters.length && isChapterScanFor(scan, scan.source, null) && hasOrderedChapterMarks(scan) &&
    rows.every((row, i) => row.index === i && row.startNs === scan.chapters[i].startNs);
  if (!aligned) return { rows, count: 0, aligned };
  let count = 0;
  const next = rows.map((row, i) => {
    const name = typeof names[i] === "string" ? names[i].trim() : "";
    if (row.exclusion || row.edited || row.candidateName || hasFixedChapterCandidate(row) ||
        (scan.timestampSource === "mkv" && scan.embeddedNames?.[i]?.trim()) ||
        (row.name.trim() && (!row.padded || !isPlaceholderChapterName(row.name))) ||
        !name || isPlaceholderChapterName(name) || name.length > CHAPTER_NAME_MAX_LENGTH || hasControlChars(name)) {
      return row;
    }
    count++;
    return { ...row, name, candidateName: name, candidateSource: "disc_guide", candidateLabel: null, padded: false };
  });
  return { rows: count ? next : rows, count, aligned };
}

export interface ChapterNameDraft {
  mkvPath: string;
  scan: ChapterScanDto;
  rows: readonly ChapterOcrRow[];
}

/** 只借用同一个文件、同一时间轴上的有效名称，绝不按可见序号或先后位置猜测。 */
export function chapterNamesForSplit(
  draft: ChapterNameDraft | null, mkvPath: string, scan: ChapterScanDto,
): Map<number, string> {
  const names = new Map<number, string>();
  if (!draft || !mkvPath.trim() || draft.mkvPath !== mkvPath || !sameChapterTimeline(draft.scan, scan) ||
      (scan.timestampSource === "mkv" && scan.source !== mkvPath.trim())) return names;
  for (const row of draft.rows) {
    const name = row.name.trim();
    if (row.exclusion || row.padded || !name || isPlaceholderChapterName(name) || name.length > CHAPTER_NAME_MAX_LENGTH ||
        hasControlChars(name) || scan.chapters[row.index]?.startNs !== row.startNs) continue;
    names.set(row.startNs, name);
  }
  return names;
}

/** 逐章拆分可直接借用文件内嵌名。匹配的草稿优先，包括手动留空和排除。 */
export function chapterSplitNameSources(
  draft: ChapterNameDraft | null, mkvPath: string, scan: ChapterScanDto, guideNames: readonly string[],
) {
  const reviewed = draft?.mkvPath === mkvPath && sameChapterTimeline(draft.scan, scan);
  const rows = reviewed ? [...draft.rows] : buildManualChapterRows(scan);
  const names = chapterNamesForSplit({ mkvPath, scan, rows }, mkvPath, scan);
  const guide = new Map<number, string>();
  if (mkvPath.trim() && (scan.timestampSource !== "mkv" || scan.source === mkvPath.trim())) {
    fillChapterGuideNames(scan, rows, guideNames).rows.forEach((row, i) => {
      if (row !== rows[i]) guide.set(row.startNs, row.name);
    });
  }
  return { names, reviewed, guide };
}

/**
 * 只移动名称，目标是生效章节中的最终位置。原序号、时间、排除状态和每个
 * 时间点的原始 OCR 候选都留在原位，便于逐行恢复。输错位置不改变草稿。
 */
export function moveChapterName(rows: ChapterOcrRow[], from: number, to: number): ChapterOcrRow[] {
  if (from === to || !Number.isInteger(from) || !Number.isInteger(to)) return rows;
  const active = rows.filter((row) => !row.exclusion);
  if (!active[from] || !active[to]) return rows;
  const [moving] = active.splice(from, 1);
  active.splice(to, 0, moving);
  let position = 0;
  return rows.map((slot) => {
    if (slot.exclusion) return slot;
    const source = active[position++];
    if (slot === source) return slot;
    // 空位也能移到漏识别的位置。默认名随时间点更新，用户输入的文字原样保留。
    const placeholder = source.padded && !source.edited && isPlaceholderChapterName(source.name);
    return {
      ...slot,
      name: placeholder ? fallbackChapterName(position - 1) : source.name,
      edited: true,
      padded: source.padded,
    };
  });
}

/** 自动生成的默认名跟随有效序号。用户输入（包括故意保留原编号的文本）不改。 */
export function renumberDefaultNames(rows: ChapterOcrRow[]): ChapterOcrRow[] {
  let ordinal = 0;
  return rows.map((row) => {
    if (row.exclusion) return row;
    const index = ordinal++;
    if (row.edited || !row.padded || !isPlaceholderChapterName(row.name)) return row;
    const name = fallbackChapterName(index);
    return name === row.name ? row : { ...row, name };
  });
}

/** Windows 日文识别常在每个字符间插空格。保留原始行，只清理点击取用的值。 */
export function menuLineName(raw: string): string {
  return raw.trim()
    .replace(/([\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}ー])\s+(?=[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}ー])/gu, "$1")
    .replace(/第\s*([0-9０-９]{1,3})\s*([話话集])/gu, "第$1$2");
}

/** 只判断这张菜单是否明确列出多集。不按盘种、时长或 OP/ED 推断内容类型。 */
export function looksLikeEpisodeMenu(lines: readonly { text: string }[]): boolean {
  const numbers = new Set<number>();
  for (const { text } of lines) {
    const line = text.normalize("NFKC").replace(/\s+/gu, " ").trim();
    const heading = line.replace(/\s/gu, "");
    if (/^(?:episodes?(?:select(?:ion)?|list)|(?:select|choose)(?:an?)?episode|选集|選集|各話選択|エピソード選択)$/iu.test(heading)) return true;
    for (const match of line.matchAll(/(?:第\s*(\d{1,3})\s*[話话集]|\bep(?:isode)?\s*\.?\s*(\d{1,3})\b)/giu)) {
      numbers.add(Number(match[1] ?? match[2]));
      if (numbers.size >= 2) return true;
    }
  }
  return false;
}

/** 把一行恢复为本次 OCR 候选名（清除手动修改标记；保留软排除）。 */
export function resetChapterRowToCandidate(row: ChapterOcrRow): ChapterOcrRow {
  const candidateName = row.candidateName?.trim() ?? "";
  const useFallback = candidateName === "" || row.candidateSource === "fallback";
  return {
    ...row,
    name: useFallback ? fallbackChapterName(row.index) : candidateName,
    edited: false,
    padded: useFallback,
  };
}

/** 手动修改过的行数（UI 提示「重新 OCR 将保留 N 个手动修改」）。 */
export function editedChapterRowCount(rows: readonly ChapterOcrRow[]): number {
  return rows.filter((row) => row.edited).length;
}

/**
 * 从纯文本批量填入章节名（蓝光网/维基/Bangumi 曲目表；时间只来自扫描结果）。
 *
 * - 按行拆分，忽略空行；
 * - 只剥离「章号前缀」（`01. ` / `2、` / `03 - ` / `1) ` / `01: ` / `01 ` /
 *   `第1章 ` / `Track 01 - `；章号范围 1..=500）且必须后接非空标题；
 *   `1984` / `2001: A Space Odyssey` 这类以数字开头的标题不会被误剥离；
 * - 完整列表按原章节位置对应，排除行占用该位置；较短列表依次填入生效章节。
 */
export function applyBatchPasteNames(
  rows: readonly ChapterOcrRow[],
  rawText: string,
): { rows: ChapterOcrRow[]; appliedCount: number; skippedEmptyLines: number; fullList: boolean } {
  const titles: string[] = [];
  let skippedEmptyLines = 0;
  for (const line of rawText.split(/\r?\n/)) {
    const title = stripChapterNumberPrefix(line);
    if (title === "") {
      skippedEmptyLines += 1;
      continue;
    }
    titles.push(title);
  }

  const fullList = rows.length > 0 && titles.length >= rows.length;
  let appliedCount = 0;
  const nextRows = rows.map((row, position) => {
    if (row.exclusion) return row;
    const title = titles[fullList ? position : appliedCount];
    if (title === undefined) return row;
    appliedCount += 1;
    return { ...row, name: title, edited: true, padded: isPlaceholderChapterName(title) };
  });
  return { rows: nextRows, appliedCount, skippedEmptyLines, fullList };
}

/**
 * 剥离行首章号前缀（仅在 1..=500 且后面还有标题时）。
 *
 * 例：`01. Opening` → `Opening`、`2、The Journey` → `The Journey`、
 * `第1章 序章` → `序章`、`Track 01 - Intro` → `Intro`；
 * `1984` / `2001: A Space Odyssey`（4 位年份）保持不变。
 */
function stripChapterNumberPrefix(line: string): string {
  const text = line.trim();
  if (text === "") return "";

  const chapterCn = /^第\s*(\d{1,3})\s*章[\s.、:：\-–—]*/u.exec(text);
  if (chapterCn !== null) {
    const number = Number(chapterCn[1]);
    if (number >= 1 && number <= 500) return text.slice(chapterCn[0].length).trim();
  }

  const track = /^(?:track|chapter)\s*(\d{1,3})(?:\s*[.、)）:：\-–—]\s*|\s+)/iu.exec(text);
  if (track !== null) {
    const number = Number(track[1]);
    if (number >= 1 && number <= 500) return text.slice(track[0].length).trim();
  }

  const generic = /^(\d{1,3})(?:\s*[.、)）:：\-–—]\s*|\s+)/u.exec(text);
  if (generic !== null) {
    const number = Number(generic[1]);
    if (number >= 1 && number <= 500) return text.slice(generic[0].length).trim();
  }

  return text;
}

/** 章节行校验结果（纯数据；UI 据此禁用写入并提供一键修复）。 */
export interface ChapterRowsValidation {
  /** 生效行数（`exclusion === null`）。 */
  activeCount: number;
  /** 被软排除的行数。 */
  excludedCount: number;
  /** 生效行中名称为空的行 index（必须补全或排除，**不静默兜底**）。 */
  emptyIndices: number[];
  /** 生效行中仍为 `Chapter N` 占位符的行数（仅警告，不阻塞）。 */
  placeholderCount: number;
  /** 生效行中重复名称的额外出现次数（2 个同名 → 1）。 */
  duplicateNamesCount: number;
  /** 生效行中超过 {@link CHAPTER_NAME_MAX_LENGTH} 的行 index。 */
  tooLongIndices: number[];
  /** 生效行中含控制字符的行 index。 */
  controlCharIndices: number[];
}

/**
 * 写入前校验（**不改写任何名称**）。
 *
 * 空名称只报告、不兜底：用户必须显式填写或排除（或点「空项填默认名」调用
 * {@link fillEmptyAndPlaceholderDefaults}）。
 */
export function validateChapterRows(rows: readonly ChapterOcrRow[]): ChapterRowsValidation {
  const active = rows.filter((row) => !row.exclusion);
  const emptyIndices: number[] = [];
  const tooLongIndices: number[] = [];
  const controlCharIndices: number[] = [];
  const nameCounts = new Map<string, number>();
  let placeholderCount = 0;

  for (const row of active) {
    const name = row.name.trim();
    if (name === "") {
      emptyIndices.push(row.index);
      continue;
    }
    if (row.padded || isPlaceholderChapterName(name)) placeholderCount += 1;
    if (name.length > CHAPTER_NAME_MAX_LENGTH) tooLongIndices.push(row.index);
    if (hasControlChars(name)) controlCharIndices.push(row.index);
    const key = name.toLowerCase();
    nameCounts.set(key, (nameCounts.get(key) ?? 0) + 1);
  }

  let duplicateNamesCount = 0;
  for (const count of nameCounts.values()) {
    if (count > 1) duplicateNamesCount += count - 1;
  }

  return {
    activeCount: active.length,
    excludedCount: rows.length - active.length,
    emptyIndices,
    placeholderCount,
    duplicateNamesCount,
    tooLongIndices,
    controlCharIndices,
  };
}

/**
 * 一键填充空名称（仅用户显式点击；把生效行中的空名填为 `Chapter N`）。
 *
 * 不做别的修改、不改变时间、不恢复被排除的行。
 */
export function fillEmptyAndPlaceholderDefaults(
  rows: readonly ChapterOcrRow[],
): ChapterOcrRow[] {
  return rows.map((row) => {
    if (row.exclusion) return row;
    if (row.name.trim() !== "") return row;
    return {
      ...row,
      name: fallbackChapterName(row.index),
      edited: true,
      padded: true,
    };
  });
}

/**
 * 写入 MKV 的请求体：**只包含生效（`exclusion === null`）行**，名称 trim，`startNs` 原样来自扫描结果。
 *
 * 空名称**不会**在这里被悄悄改成 `Chapter N`：调用方必须先通过
 * {@link validateChapterRows} 处理空项。绝不重新计算/猜测时间。
 */
export function buildChapterApplyPayload(
  rows: readonly ChapterOcrRow[],
): ChapterApplyInputDto[] {
  return rows
    .filter((row) => !row.exclusion)
    .map((row) => ({
      name: row.name.trim(),
      startNs: row.startNs,
    }));
}

/* ─── 展示格式化 ─────────────────────────────────────────────────────────── */

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

function pad3(value: number): string {
  return String(value).padStart(3, "0");
}

/**
 * 章节起点 ns → `h:mm:ss.mmm`（仅展示；非法值显示 `—`）。
 *
 * 例：`0 → 0:00:00.000`、`4_500_000_000 → 0:00:04.500`。
 */
export function formatChapterTimestamp(startNs: number): string {
  if (!Number.isFinite(startNs) || startNs < 0) return "—";
  const totalMs = Math.floor(startNs / 1_000_000);
  const ms = totalMs % 1000;
  const totalSeconds = Math.floor(totalMs / 1000);
  const seconds = totalSeconds % 60;
  const totalMinutes = Math.floor(totalSeconds / 60);
  const minutes = totalMinutes % 60;
  const hours = Math.floor(totalMinutes / 60);
  return `${hours}:${pad2(minutes)}:${pad2(seconds)}.${pad3(ms)}`;
}

/** 章节扫描摘要（标题 / 时长 / 章节数 / 单段/多段）。 */
export function chapterScanSummary(scan: ChapterScanDto): string {
  if (scan.timestampSource === "mkv") {
    return tr("MKV 内嵌章节 · {0} 章 · 总时长 {1}", scan.chapters.length, formatChapterTimestamp(scan.totalDurationNs));
  }
  const playlist =
    scan.playlistId !== null
      ? `${scan.playlistId}.mpls`
      : scan.playlistPath.split(/[\\/]/).pop() || "MPLS";
  const segments = scan.multiSegment ? tr("多段") : tr("单段");
  return tr("{0} 个章节 · 总时长 {1} · {2} · {3}", scan.chapters.length, formatChapterTimestamp(
    scan.totalDurationNs,
  ), playlist, segments);
}

/** OCR 候选来源文案（UI 徽标）。 */
export function chapterCandidateSourceLabel(source: string | null): string {
  if (source === "embedded") return tr("内嵌");
  if (source === "disc_guide") return tr("盘表");
  if (source === "number_label") return tr("数字标签");
  if (source === "ocr_line") return tr("识别行");
  if (source === "fallback") return tr("兜底名");
  return tr("手动");
}

/* ─── 错误提示（后端稳定码 → 可操作中文）────────────────────────────────── */

/** 从后端错误串 `[CODE] 说明` 提取稳定码。 */
export function chapterErrorCode(message: string): string | null {
  const match = /^\[([A-Z_]+)\]/.exec(message.trim());
  return match?.[1] ?? null;
}

/** 播放器未运行（截图前置条件不满足）。 */
export function isChapterPlayerNotRunning(message: string): boolean {
  return chapterErrorCode(message) === "CHAPTER_PLAYER_NOT_RUNNING";
}

/** 稳定错误码 → 可操作提示（未知码返回 `null`，UI 原样展示后端说明）。 */
export const CHAPTER_ERROR_HINTS: Readonly<Record<string, string>> = labels({
  CHAPTER_PLAYER_NOT_RUNNING:
    "播放器未运行，请先点击「① 播放光盘菜单」，进入章节页后再截取。",
  CHAPTER_CAPTURE_FAILED:
    "截取菜单失败，请确认 mpv 正在显示菜单画面且窗口未最小化，然后重试。",
  CHAPTER_INTERNAL_ERROR: "章节操作出现内部错误，请重试；若持续失败请查看日志。",
  MPLS_SOURCE_INVALID: "来源路径无效，请选择光驱、BDMV 目录或蓝光 ISO。",
  MPLS_SOURCE_NOT_FOUND: "来源不存在，请确认光盘、ISO 或 BDMV 目录仍可访问。",
  MPLS_SOURCE_UNSUPPORTED:
    "不支持该来源，请使用光驱、BDMV 目录、PLAYLIST 目录、.mpls 文件或蓝光 ISO。",
  MPLS_ISO_READ_FAILED: "读取 ISO 内的 UDF 结构失败，请确认这是完整的蓝光 ISO。",
  MPLS_PLAYLIST_NOT_FOUND:
    "未找到播放列表（MPLS），请确认光盘或 ISO 内存在 BDMV\\PLAYLIST。",
  MPLS_PLAYLIST_ID_INVALID: "播放列表编号无效，请重新读取视频列表后再试。",
  MPLS_PLAYLIST_ID_MISMATCH:
    "播放列表编号与文件不一致，请重新读取视频列表后重试。",
  MPLS_NO_PLAYLISTS: "PLAYLIST 目录下没有可解析的 .mpls 文件，请更换蓝光来源。",
  MPLS_TRUNCATED: "MPLS 文件不完整，请重新解包或更换光盘。",
  MPLS_BAD_MAGIC: "MPLS 文件格式异常，不是有效的蓝光播放列表。",
  OCR_IMAGE_NOT_FOUND: "菜单截图不存在，请重新截取当前菜单。",
  OCR_IMAGE_INVALID: "无法读取菜单截图，请重新截取当前菜单。",
  OCR_CACHE_UNAVAILABLE: "请在运行 Blushift 的主机上确认应用的章节菜单截图缓存可访问。",
  OCR_IMAGE_TOO_LARGE: "菜单截图过大，请降低分辨率或重新截取后重试。",
  OCR_LANGUAGE_UNSUPPORTED: "不支持该 OCR 语言，请从下拉列表重新选择。",
  OCR_LANGUAGE_UNAVAILABLE:
    "本机缺少所选 OCR 语言包，请在 Windows「设置 → 时间和语言 → 语言」中添加后重试。",
  OCR_WINRT_UNAVAILABLE:
    "Windows OCR 不可用，请确认系统为 Windows 10/11 且已安装对应语言包。",
  OCR_TIMEOUT: "OCR 超时，请重试（首次加载语言模型可能较慢）。",
  OCR_POWERSHELL_NOT_FOUND: "找不到 PowerShell，请确认系统 PowerShell 可用。",
  OCR_PROCESS_FAILED: "OCR 执行失败，请重试或更换语言。",
  OCR_AI_CONFIG: "请检查服务地址、模型 ID 和密钥。",
  OCR_AI_PREFERENCES: "无法保存模型设置，请检查服务地址和本地存储。",
  OCR_AI_WEB_STORE: "无法保存或移除密钥，请检查服务器存储权限。",
  OCR_AI_WEB_PROVIDER: "服务器未启用这个模型地址，请检查 BLUSHIFT_WEBUI_AI_BASE_URLS。",
  OCR_AI_PREVIEW_CHANGED: "服务器上的截图已更改，请更新预览后重新识别。",
  OCR_AI_KEY_STORE: "系统凭据库不可用，请先解锁，或临时输入密钥。",
  OCR_AI_KEY_MISSING: "找不到已保存的密钥，请重新输入。",
  OCR_AI_KEY_SCOPE: "密钥与服务地址或协议不匹配，请检查设置。",
  OCR_AI_KEY_SIZE: "密钥超过系统凭据库的长度限制，可临时使用。",
  OCR_AI_IMAGE: "截图无法读取或过大，请重新截取菜单。",
  OCR_AI_RESULT: "结果不完整或章号有冲突，本页未填入。",
  OCR_AI_EMPTY: "未识别到标题，请确认截图里有清晰的菜单文字。",
  OCR_AI_TIMEOUT: "服务响应超时，请检查网络或稍后重试。",
  OCR_AI_CONNECTION: "无法连接模型服务，请检查地址和网络。",
  OCR_AI_BUSY: "另一页菜单正在识别，请稍候。",
  OCR_AI_AUTH: "密钥无效或没有访问权限，请检查服务和密钥。",
  OCR_AI_CREDIT: "服务账户余额不足。",
  OCR_AI_LIMIT: "已达到服务请求上限，请稍后再试。",
  OCR_AI_MODELS: "未能获取模型列表，可手动输入模型 ID。",
  OCR_AI_HTTP: "服务拒绝了请求，请检查接口协议、地址和模型的图片支持。",
  OCR_RESULT_INVALID: "无法解析 OCR 返回结果，请重试。",
  OCR_ENGINE_UNSUPPORTED:
    "不支持该 OCR 引擎，请选择「自动」、「Windows OCR」或「PaddleOCR 增强」。",
  OCR_ENGINE_UNAVAILABLE:
    "当前主机或构建不支持所选 OCR 引擎。请切换可用引擎，或仅读取时间并手动填写。",
  OCR_PADDLE_MODELS_MISSING:
    "PaddleOCR 模型未安装：请点击「下载增强 OCR（约 31 MB）」安装，或将引擎切换为「自动」或「Windows OCR」。",
  OCR_PADDLE_MODELS_INVALID:
    "PaddleOCR 模型文件损坏或校验失败，请重新下载；若使用了自定义模型目录，请检查文件完整性。",
  OCR_PADDLE_MODELS_OVERRIDE_INVALID:
    "环境变量 BLUSHIFT_PADDLEOCR_MODELS 指向的模型不可用，请修正或移除该变量（生效期间禁用自动安装）。",
  OCR_PADDLE_ENGINE_FAILED:
    "PaddleOCR 识别失败：可重试或改用 Windows OCR；自动模式下会自动回退到 Windows OCR 并提示原因。",
  OCR_PADDLE_DOWNLOAD_FAILED:
    "模型下载失败，请检查网络或代理后重试（临时文件已清理，旧模型不受影响）。",
  OCR_PADDLE_MODEL_INVALID:
    "下载的模型文件校验失败，请重试；若网络被拦截请检查代理。",
  OCR_PADDLE_INSTALL_FAILED:
    "模型安装失败，请重试；原有模型未受影响。",
  OCR_PADDLE_INSTALL_RUNNING:
    "已有模型安装正在进行，请等待完成或先点击「取消安装」。",
  OCR_PADDLE_INSTALL_CANCELLED:
    "已取消模型安装，原有模型保持不变，可稍后重新下载。",
  OCR_PADDLE_INSTALL_TIMEOUT:
    "模型安装超时（15 分钟），请检查网络后重试。",
  MKV_INPUT_INVALID: "MKV 路径无效，请确认文件路径。",
  MKV_NOT_FOUND: "MKV 文件不存在，请确认文件仍在输出目录中。",
  MKV_UNSUPPORTED: "不支持该文件，只能向 .mkv 文件写入章节。",
  CHAPTERS_EMPTY: "没有可写入的章节，请先识别或填写章节名。",
  CHAPTER_TOO_MANY: "章节数超过上限（500），请减少后再试。",
  CHAPTER_NAME_INVALID: "章节名无效，请检查是否为空或包含非法字符。",
  CHAPTER_TIME_INVALID: "章节时间无效，请重新读取 MPLS 后再写入。",
  CHAPTER_IO_FAILED: "写入章节失败，请确认 MKV 文件未被播放器占用。",
  MKVTOOLNIX_DAMAGED: "请在运行环境中修复 MKVToolNix，或选择已有目录。",
  MKVPROPEDIT_NOT_FOUND:
    "未找到 mkvpropedit。可直接安装 MKVToolNix，或在运行环境中选择已有目录。",
  MKVPROPEDIT_FAILED: "mkvpropedit 写入失败，请查看错误详情并确认 MKV 未被占用。",
  MKVPROPEDIT_TIMEOUT: "mkvpropedit 超时，请关闭占用该 MKV 的播放器后重试。",
});

export function describeChapterOcrError(message: string, isWebUi = false): string | null {
  const code = chapterErrorCode(message);
  if (code === null) return null;
  if (isWebUi && MKV_SERVER_TOOL_HINTS[code]) return MKV_SERVER_TOOL_HINTS[code];
  return CHAPTER_ERROR_HINTS[code] ?? null;
}

/** 部分稳定码也会在写入阶段使用；读取 MKV 时不提示用户重扫原盘或更改写入权限。 */
export function describeChapterScanError(message: string, embedded: boolean, isWebUi = false): string | null {
  if (embedded) {
    switch (chapterErrorCode(message)) {
      case "CHAPTERS_EMPTY": return tr("此 MKV 没有内嵌章节。");
      case "CHAPTER_IO_FAILED": return tr("请确认来源仍可访问。");
      case "CHAPTER_TIME_INVALID":
      case "MKV_UNSUPPORTED": return tr("请选择含有效章节的 MKV，或改用原盘 MPLS。");
    }
  }
  return describeChapterOcrError(message, isWebUi);
}
