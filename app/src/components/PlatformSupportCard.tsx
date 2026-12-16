import { labels, tr } from "../i18n/text.ts";
import { TaskDetails } from "./TaskDetails";
import { newOutputPath } from "../lib/mediaPaths";
import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  PLATFORM_PROGRESS_EVENT,
  dialogPickFile,
  dialogPickFolder,
  platformSupportConfigGet,
  platformSupportConfigSet,
  ps3DecryptIso,
  ps3ExportGame,
  ps3ProbeDrive,
  ps3ScanPath,
  ps3TaskCancel,
  ps3WorkflowRun,
  psDiscProbe,
  psDiscWorkflowRun,
  toErrorMessage,
} from "../lib/ipc";
import type {
  PlatformCapabilitiesDto,
  PlatformKind,
  PlatformProgressEventDto,
  PlatformScanDto,
  PlatformSupportConfigDto,
  PlatformSupportSettings,
  Ps3DecryptReportDto,
  Ps3ExportReportDto,
  Ps3WorkflowAction,
  Ps3WorkflowReportDto,
  Ps3WorkflowRequest,
  PsDiscImageDto,
  PsDiscWorkflowReportDto,
  PsDiscWorkflowRequest,
} from "../lib/types";
import { formatBytes, formatDriveBadge, normalizeDriveId } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import type { PlayStationDisc } from "../lib/opticalMedia";
import { ErrorNote } from "./ErrorNote";
import { SegmentedControl } from "./SegmentedControl";
import { useToast } from "./Toast";

/** 本地表单（空串 = 未配置；保存时转 null）。 */
interface ConfigForm {
  rawOnly: boolean;
  externalToolsEnabled: boolean;
  keyDir: string;
  ps3OutputRoot: string;
}

function formFromSettings(settings: PlatformSupportSettings): ConfigForm {
  return {
    rawOnly: settings.rawOnly,
    externalToolsEnabled: settings.externalToolsEnabled,
    keyDir: settings.keyDir ?? "",
    ps3OutputRoot: settings.ps3OutputRoot ?? "",
  };
}

function settingsFromForm(form: ConfigForm): PlatformSupportSettings {
  const optional = (value: string): string | null => {
    const trimmed = value.trim();
    return trimmed === "" ? null : trimmed;
  };
  return {
    rawOnly: form.rawOnly,
    externalToolsEnabled: form.externalToolsEnabled,
    keyDir: optional(form.keyDir),
    ps3OutputRoot: optional(form.ps3OutputRoot),
  };
}

function newTaskId(prefix: string): string {
  const random =
    typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;
  return `${prefix}-${random}`;
}

const CONFIDENCE_LABEL: Record<string, string> = labels({
  strong: "强证据",
  medium: "中证据",
  weak: "弱证据",
  none: "未识别",
});

const METADATA_STATUS_LABEL: Record<string, string> = labels({
  readable: "可读",
  partial: "部分可读",
  locked: "受限（未读取或加密）",
  unknown: "未知",
});

const KEY_DIR_STATUS_LABEL: Record<string, string> = labels({
  detected: "已检测到",
  missing: "路径不存在",
  invalidKind: "类型不符",
});

const KEY_DIR_NOTE: Record<string, string> = labels({
  detected: "选择此目录后，会先查找本地密钥，再查内置库。",
  missing: "无法访问该目录。请检查路径，或直接使用内置库。",
  invalidKind: "请选择文件夹，或留空使用内置库。",
});

const PS3_HINTS: Record<string, string> = labels({
  PS3_DECRYPT_DISABLED: "在设置中关闭「仅允许原盘备份」并保存后即可解密。",
  PS3_DECRYPT_DIRECTORY: "请选择已有的文件夹来保存解密后的 ISO。",
  PS3_KEY_NOT_FOUND: "未找到匹配的密钥。请核对光盘版本，或指定 dkey 文件。",
  PS3_KEY_DIRECTORY: "请检查本地密钥目录，或取消勾选该目录。",
  PS3_KEY_NETWORK: "无法下载 Redump 密钥库，请检查网络或指定 dkey 文件。",
  PS3_KEY_ARCHIVE: "无法读取密钥压缩包。请检查文件是否完整且不超过 8 MiB。",
  PS3_KEY_LIMIT: "密钥数量过多。请缩小查找范围，或指定 dkey 文件。",
});

function platformError(error: string) {
  const code = /^\[([A-Z0-9_]+)\]/.exec(error)?.[1];
  // Fixed errors need one translated explanation. Keep variable diagnostics verbatim.
  if (code && Object.prototype.hasOwnProperty.call(PS3_HINTS, code)) {
    return { title: PS3_HINTS[code], message: `[${code}]` };
  }
  const title = code === "PS3_EXPORT_INVALID_INPUT" ? tr("请检查导出源，并选择空文件夹或新路径。")
    : code === "PS3_KEY_PROBE" ? tr("无法验证密钥。若镜像已解密，请直接导出。")
    : code === "PS3_DKEY_UNREADABLE" || code === "PS3_DKEY_INVALID"
      ? tr("请检查指定的密钥文件，或留空使用内置库。")
      : tr("PlayStation 操作失败");
  return { title, message: error };
}

const CAPABILITY_STATE_LABEL: Record<string, string> = labels({
  available: "可用",
  externalTool: "仅外部工具",
  experimental: "实验性",
  unsupported: "不支持",
});

const CAPABILITY_LABELS = labels({
  probe: "探测", metadata: "元数据", rawDump: "整盘备份", decrypt: "解密", export: "导出",
} satisfies Record<keyof PlatformCapabilitiesDto, string>);

const PS3_NOTES = labels({
  probe: "只读识别指定光驱、ISO 或已挂载 PS3_GAME 目录。不会提升权限或操作托盘。",
  metadata: "从目录或可读 ISO 的 PARAM.SFO 解析 TITLE、TITLE_ID、APP_VER 和 VERSION；无法读取时保留盘头信息。",
  rawDump: "按光驱报告的容量只读备份 2048 字节逻辑扇区并计算 SHA-256。需要兼容光驱和读取权限。",
  decrypt: "解密时默认使用内置密钥库离线匹配，也可指定 dkey 文件。桌面解密须关闭「仅允许原盘备份」。",
  export: "从可读 ISO 或游戏目录导出 PS3_GAME 和已有的 PS3_DISC.SFB，保留原始 EBOOT。",
} satisfies Record<keyof PlatformCapabilitiesDto, string>);

const PS_DISC_NOTES = labels({
  probe: "只读检查 ISO、BIN 或 CUE 的引导文件和可执行头。",
  metadata: "显示启动文件、轨数及可识别的盘号，不猜测游戏名。",
  decrypt: "普通游戏数据可直接读取，不提供专有保护解密。",
  export: "保留镜像，不另行解包。",
});

function capabilityNote(platform: PlatformKind, key: keyof PlatformCapabilitiesDto, fallback: string) {
  if (platform === "ps3") return PS3_NOTES[key];
  if (platform === "ps1" || platform === "ps2") {
    if (key !== "rawDump") return PS_DISC_NOTES[key];
    return platform === "ps1" ? tr("redumper 备份 CD 为 2352 字节 BIN/CUE，保留音轨。")
      : tr("redumper 备份 CD 为 2352 字节 BIN/CUE，DVD 为 2048 字节逻辑 ISO。");
  }
  return platform === "xbox" || platform === "saturn" ? tr("暂不支持此平台。") : fallback;
}

function confidenceBadgeClass(confidence: string): string {
  switch (confidence) {
    case "strong":
      return "badge ok";
    case "medium":
      return "badge neutral";
    case "weak":
      return "badge warn";
    default:
      return "badge neutral";
  }
}

function capabilityBadgeClass(state: string): string {
  switch (state) {
    case "available":
      return "badge ok";
    case "experimental":
    case "externalTool":
      return "badge warn";
    default:
      return "badge neutral";
  }
}

interface DiscForm {
  drive: string;
  wait: string;
  redumperPath: string;
  expectedPlatform: "" | PsDiscImageDto["platform"];
  expectedTitleId: string;
  outputDir: string;
}

const EMPTY_DISC: DiscForm = {
  drive: "", wait: "", redumperPath: "",
  expectedPlatform: "", expectedTitleId: "", outputDir: "",
};

function isLocalAbsolutePath(path: string) {
  return /^(?:[a-z]:[\\/]|\/(?![\\/]))/i.test(path) && !path.split(/[\\/]/).includes("..");
}

function discRequest(input: DiscForm): PsDiscWorkflowRequest | string {
  const outputDir = input.outputDir.trim();
  const expectedTitleId = input.expectedTitleId.trim().toUpperCase();
  const drive = normalizeDriveId(input.drive);
  if (!drive) return tr("请明确指定一个光驱，例如 F: 或 /dev/sr0。");
  const request: PsDiscWorkflowRequest = { action: "raw", drive, outputDir };
  const wait = input.wait.trim();
  if (wait) {
    if (!/^[1-9]\d*$/.test(wait) || Number(wait) > 86400) return tr("等待秒数为 1 至 86400，立即读取请留空。");
    request.waitForDiscSeconds = Number(wait);
  }
  const redumperPath = input.redumperPath.trim();
  if (redumperPath) {
    if (!isLocalAbsolutePath(redumperPath)) return tr("请指定 redumper 的完整路径。");
    request.redumperPath = redumperPath;
  }
  if (input.expectedPlatform) request.expectedPlatform = input.expectedPlatform;
  if (expectedTitleId) {
    if (!/^[A-Z]{4}-\d{5}$/.test(expectedTitleId)) return tr("请核对盘号，例如 SLUS-12345。");
    request.expectedTitleId = expectedTitleId;
  }
  if (!isLocalAbsolutePath(outputDir)) return tr("请指定尚未存在的完整输出目录路径。");
  return request;
}

function approveDisc(request: PsDiscWorkflowRequest, preview: PsDiscWorkflowReportDto): PsDiscWorkflowRequest | string {
  const { redumper } = preview;
  if (preview.dryRun !== true || preview.action !== request.action || preview.outputDir !== request.outputDir
    || preview.drive !== request.drive || preview.waitForDiscSeconds !== (request.waitForDiscSeconds ?? null)
    || preview.expectedPlatform !== (request.expectedPlatform ?? null)
    || preview.expectedTitleId !== (request.expectedTitleId ?? null)
    || !redumper || typeof redumper.ready !== "boolean" || !/^[0-9a-f]{64}$/.test(redumper.sha256)
    || (request.redumperPath
      ? redumper.managed !== false || !redumper.ready || redumper.path !== request.redumperPath
      : redumper.managed !== true)) {
    return tr("请重新预演并核对工具摘要。");
  }
  return {
    ...request,
    confirmOwnedDisc: true,
    approvedRedumperSha256: redumper.sha256,
    ...(redumper.managed && !redumper.ready && { allowDownloads: true }),
  };
}

function dependencyStatus(dependency: { managed: boolean; ready: boolean }) {
  if (dependency.managed && !dependency.ready) return tr("托管 · 待下载");
  if (dependency.ready === false) return tr("自备 · 未就绪");
  return dependency.managed ? tr("托管 · 已就绪") : tr("自备");
}

function DiscResult({ image, report }: { image: PsDiscImageDto | null; report: PsDiscWorkflowReportDto | null }) {
  if (!image && !report) return null;
  const redumper = report?.redumper;
  return (
    <div className="headless-status" role="status" style={{ overflowWrap: "anywhere" }}>
      {report && <strong>{report.dryRun ? tr("预演（未运行工具）") : tr("上次任务完成")} · {formatDriveBadge(report.drive)} · {report.outputDir}</strong>}
      {image ? (
        <div>{tr("{0} · {1} · {2} · {3} 轨 · {4} 字节/扇区",
          image.platform.toUpperCase(),
          image.titleId ?? tr("盘号未知"),
          image.bootPath,
          image.trackCount,
          image.sectorSize,
        )}</div>
      ) : <div>{tr("备份后核对平台和盘号，预演不访问光驱。")}</div>}
      {redumper && <div className="mono">
        {redumper.name}（{dependencyStatus(redumper)}）{redumper.managed && " · GitHub superg/redumper b779"}
        <br />{redumper.path} · SHA-256 {redumper.sha256}
      </div>}
      {report && report.backupFiles.length > 0 && (
        <details>
          <summary>{tr("备份文件与校验值（{0}）", report.backupFiles.length)}</summary>
          {report.backupFiles.map((file) => (
            <div className="mono" key={file.path}>{file.path} · {formatBytes(file.bytes)} · SHA-256 {file.sha256}</div>
          ))}
        </details>
      )}
    </div>
  );
}

const WORKFLOW_ACTIONS = labels({
  raw: "备份原盘（ISO）",
  decrypt: "解密备份",
  export: "导出游戏文件",
});

interface WorkflowForm {
  action: Ps3WorkflowAction;
  source: "drive" | "iso" | "directory";
  drive: string;
  sourcePath: string;
  wait: string;
  expectedTitleId: string;
  outputDir: string;
  dkeyPath: string;
  decryptBeforeExport: boolean;
  searchKeyDir: boolean;
  useRedump: boolean;
}

const EMPTY_WORKFLOW: WorkflowForm = {
  action: "raw", source: "drive", drive: "", sourcePath: "", wait: "",
  expectedTitleId: "", outputDir: "", dkeyPath: "",
  searchKeyDir: false, useRedump: false, decryptBeforeExport: false,
};

function workflowDecrypts(input: WorkflowForm): boolean {
  return input.source !== "directory" && (input.action === "decrypt"
    || (input.action === "export" && input.decryptBeforeExport));
}

function workflowRequest(
  input: WorkflowForm,
  settings: Pick<PlatformSupportSettings, "rawOnly" | "keyDir">,
  dryRun: boolean,
): Ps3WorkflowRequest | string {
  const { action, source } = input;
  if (!Object.prototype.hasOwnProperty.call(WORKFLOW_ACTIONS, action)) return tr("请指定有效的 PS3 操作。");
  const outputDir = input.outputDir.trim();
  const expectedTitleId = input.expectedTitleId.trim().toUpperCase();
  const common = {
    outputDir,
    ...(expectedTitleId && { expectedTitleId }),
    ...(!dryRun && { confirmOwnedDisc: true }),
  };
  const drive = normalizeDriveId(input.drive);
  const wait = input.wait.trim();
  const sourcePath = input.sourcePath.trim();
  if (source === "drive") {
    if (!drive) return tr("请明确指定一个光驱，例如 F: 或 /dev/sr0。");
    if (wait && (!/^[1-9]\d*$/.test(wait) || Number(wait) > 4294967295)) {
      return tr("等待秒数须为正整数；立即读取请留空。");
    }
  } else if (!isLocalAbsolutePath(sourcePath)) {
    return tr("请指定源文件或目录的完整路径。");
  }
  if (!isLocalAbsolutePath(outputDir)) return tr("请指定尚未存在的完整输出目录路径。");
  if (expectedTitleId && !/^[A-Z]{4}-?\d{5}$/.test(expectedTitleId)) {
    return tr("请核对 TITLE_ID，例如 BCES01584。");
  }
  const disc = { drive: drive ?? "", ...(wait && { waitForDiscSeconds: Number(wait) }) };
  if (action === "raw") {
    if (source !== "drive") return tr("原盘备份仅支持光驱。");
    return { ...common, ...disc, action };
  }
  if (source === "directory" && action === "decrypt") return tr("解密不支持游戏目录。");
  const decrypt = workflowDecrypts(input);
  const dkeyPath = decrypt ? input.dkeyPath.trim() : "";
  const searchKeyDir = decrypt && input.searchKeyDir;
  const useRedump = decrypt && input.useRedump;
  const dkeyDir = searchKeyDir ? settings.keyDir?.trim() : undefined;
  if (dkeyPath && (searchKeyDir || useRedump)) return tr("指定 dkey 文件时不能同时自动匹配。");
  if (dkeyPath && !isLocalAbsolutePath(dkeyPath)) return tr("请指定 dkey 文件的完整路径。");
  if (searchKeyDir && (!dkeyDir || !isLocalAbsolutePath(dkeyDir))) return tr("请先在设置中保存本地密钥目录。");
  if (!dryRun && decrypt && settings.rawOnly) return PS3_HINTS.PS3_DECRYPT_DISABLED;
  return {
    action,
    ...common,
    ...(source === "drive" ? disc : { sourcePath }),
    ...(decrypt && action === "export" && { decryptBeforeExport: true }),
    ...(dkeyPath && { dkeyPath }),
    ...(dkeyDir && { dkeyDir }),
    ...(useRedump && { useRedump }),
    ...(decrypt && !dryRun && { allowDecrypt: true }),
  };
}

const PHASE_LABELS: Record<string, string> = labels({
  dependencies: "准备依赖",
  wait: "等待插盘", probe: "识别光盘", raw: "整盘备份", split: "分轨", verify: "校验备份",
  keyLookup: "匹配密钥", decrypt: "解密", export: "导出",
});

function WorkflowReport({ report }: { report: Ps3WorkflowReportDto }) {
  return (
    <div className="headless-status" role="status" style={{ overflowWrap: "anywhere" }}>
      <div className="headless-status-row">
        <span className={report.dryRun ? "badge neutral" : "badge ok"}>
          {report.dryRun ? tr("预演 · 未执行") : tr("上次任务完成")}
        </span>
        <b>{WORKFLOW_ACTIONS[report.action]}</b>
        <span className="mono">{report.titleId ?? tr("TITLE_ID 未确定")}</span>
        {report.appVersion && <span className="mono">APP_VER {report.appVersion}</span>}
      </div>
      <div>{report.stages.map((stage) => PHASE_LABELS[stage] ?? stage).join(" → ")}</div>
      <div className="mono">{tr("输出 · {0}", report.outputDir)}</div>
      {report.keySource ? (
        <div>{tr("密钥来源 · {0}", { file: tr("指定文件"), local: tr("本地自动匹配"), bundled: tr("内置密钥库"), redump: tr("Redump 公开库") }[report.keySource])}</div>
      ) : report.dryRun && report.stages.includes("keyLookup") && (
        <div>{report.useRedump
          ? tr("离线匹配失败后才会通过明文 HTTP 下载 Redump 整库。本次检查未联网。")
          : tr("执行时将离线匹配密钥。本次检查未读取密钥。")}</div>
      )}
      {report.raw && (
        <div className="mono">{tr("原盘 · {0} · SHA-256 {1}", formatBytes(report.raw.sizeBytes), report.raw.sha256)}</div>
      )}
      {report.decrypted && <div className="mono">{tr("已解密 · {0}", report.decrypted.outputPath)}</div>}
      {report.exported && (
        <div className="mono">{tr("已导出 {0} 个文件 · {1}", report.exported.files, report.exported.manifestPath)}</div>
      )}
    </div>
  );
}

export interface PlayStationActivity {
  taskId: string;
  drive: string | null;
  label: string;
  phaseLabel: string;
  /** 等待、识别和校验等阶段的计数单位不是字节。 */
  bytes: Pick<PlatformProgressEventDto, "phase" | "processedBytes" | "totalBytes"> | null;
  cancelBusy: boolean;
  cancel: () => Promise<void>;
}

function byteProgress(progress: PlatformProgressEventDto | null) {
  return progress && ["raw", "decrypt", "export"].includes(progress.phase) ? progress : null;
}

interface PlatformProps {
  drive: string;
  platform: PlayStationDisc | null;
  revision: number;
  onReturnToLocal?: () => void;
  onActivity: (activity: PlayStationActivity | null) => void;
}

const DISC_VIEWS = [
  { value: "ps12", label: "PS1 / PS2" },
  { value: "ps3", label: "PS3" },
] as const;

const TOOL_VIEWS = [
  { id: "files", get label() { return tr("镜像工具"); } },
  { id: "settings", get label() { return tr("设置"); } },
] as const;

type PsView = typeof DISC_VIEWS[number]["value"] | typeof TOOL_VIEWS[number]["id"];

function discDefaults(drive: string, platform: PlayStationDisc | null): DiscForm {
  return { ...EMPTY_DISC, drive, expectedPlatform: platform === "ps1" || platform === "ps2" ? platform : "" };
}

export function PlatformSupportCard(props: PlatformProps) {
  const { host, isWebUi } = useHostCapabilities();
  if (isWebUi || host !== "desktop_gui") {
    return (
      <div className="media-empty">
        <h2>{tr("PlayStation 光盘备份")}</h2>
        <p>{tr("请在桌面应用中选择光驱，放入 PlayStation 光盘进行备份。")}</p>
      </div>
    );
  }
  return <DesktopPlatformSupportCard {...props} />;
}

function DesktopPlatformSupportCard({ drive, platform, revision, onReturnToLocal, onActivity }: PlatformProps) {
  const sourceId = `${drive}:${revision}:${platform ?? ""}`;
  const discView = platform === "ps1" || platform === "ps2" ? "ps12" : "ps3";
  const [boundSource, setBoundSource] = useState(sourceId);
  // 两个入口共享同一份镜像、配置和任务。切到本地文件时保留光驱页原有的选择。
  const [driveView, setDriveView] = useState<PsView>(discView);
  const [fileView, setFileView] = useState<"files" | "settings">("files");
  const view = onReturnToLocal ? fileView : driveView;
  const [lastDiscView, setLastDiscView] = useState<"ps12" | "ps3">(discView);
  const onDiscPage = view === "ps12" || view === "ps3";
  const toast = useToast();
  const mountedRef = useRef(true);
  const activeTaskRef = useRef<string | null>(null);
  const [config, setConfig] = useState<PlatformSupportConfigDto | null>(null);
  const [form, setForm] = useState<ConfigForm | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<
    "load" | "save" | "pick" | "scan" | "decrypt" | "export" | "workflow" | "preview" | "disc" | "discPreview" | "discProbe" | "ps3Probe" | null
  >(null);

  const [disc, setDisc] = useState(() => discDefaults(drive, platform));
  const [imagePath, setImagePath] = useState("");
  const [discImage, setDiscImage] = useState<PsDiscImageDto | null>(null);
  const [discReport, setDiscReport] = useState<PsDiscWorkflowReportDto | null>(null);
  const [workflow, setWorkflow] = useState(() => ({ ...EMPTY_WORKFLOW, drive }));
  const [workflowReport, setWorkflowReport] = useState<Ps3WorkflowReportDto | null>(null);

  const [scan, setScan] = useState<PlatformScanDto | null>(null);

  const [isoPath, setIsoPath] = useState("");
  const [keyPath, setKeyPath] = useState("");
  const [decryptOutputDir, setDecryptOutputDir] = useState("");
  const [decryptReport, setDecryptReport] = useState<Ps3DecryptReportDto | null>(null);

  const [exportSource, setExportSource] = useState("");
  const [exportOutputDir, setExportOutputDir] = useState("");
  const [exportReport, setExportReport] = useState<Ps3ExportReportDto | null>(null);

  const [progress, setProgress] = useState<PlatformProgressEventDto | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(async () => {
    setBusy("load");
    setError(null);
    try {
      const next = await platformSupportConfigGet();
      if (!mountedRef.current) return;
      setConfig(next);
      setForm(formFromSettings(next.settings));
      setDiscReport(null);
      setWorkflow((current) => ({ ...current, searchKeyDir: false, useRedump: false }));
      setWorkflowReport(null);
    } catch (loadError) {
      if (mountedRef.current) setError(toErrorMessage(loadError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  /* ── 监听后端进度事件（仅处理本卡片发起的任务）── */
  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | null = null;
    listen<PlatformProgressEventDto>(PLATFORM_PROGRESS_EVENT, (incoming) => {
      if (disposed) return;
      const payload = incoming.payload;
      if (payload === null || typeof payload !== "object") return;
      if (activeTaskRef.current === null || payload.taskId !== activeTaskRef.current) return;
      setProgress(payload);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => {
        // 事件监听失败不阻断操作：进度只是辅助展示。
      });
    return () => {
      disposed = true;
      if (unlisten !== null) unlisten();
    };
  }, []);

  const updateForm = useCallback((patch: Partial<ConfigForm>) => {
    setForm((current) => (current === null ? current : { ...current, ...patch }));
  }, []);

  const saveConfig = useCallback(async () => {
    if (form === null) return;
    setBusy("save");
    setError(null);
    try {
      const saved = await platformSupportConfigSet(settingsFromForm(form));
      if (!mountedRef.current) return;
      setConfig(saved);
      setForm(formFromSettings(saved.settings));
      setDiscReport(null);
      setWorkflow((current) => ({ ...current, searchKeyDir: false, useRedump: false }));
      setWorkflowReport(null);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("PlayStation 备份设置已保存"),
        message: [
          saved.settings.externalToolsEnabled ? tr("已允许 PS1 / PS2 使用 redumper") : tr("已禁用 redumper"),
          saved.settings.rawOnly ? tr("PS3 解密已关闭") : tr("已允许 PS3 解密"),
        ].join(" · "),
        detail: saved.warning ?? undefined,
      });
    } catch (saveError) {
      if (mountedRef.current) setError(toErrorMessage(saveError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [form, toast]);

  const pickScanFile = useCallback(async () => {
    setBusy("scan");
    setError(null);
    try {
      const picked = await dialogPickFile({
        title: tr("选择 PS3 原始 ISO"),
        filters: [{ name: tr("光盘镜像（ISO/IMG）"), extensions: ["iso", "img"] }],
      });
      if (picked === null || !mountedRef.current) return;
      const result = await ps3ScanPath(picked);
      if (mountedRef.current) setScan(result);
    } catch (scanError) {
      if (mountedRef.current) setError(toErrorMessage(scanError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, []);

  const pickScanFolder = useCallback(async () => {
    setBusy("scan");
    setError(null);
    try {
      const picked = await dialogPickFolder({
        title: tr("选择 PS3 游戏目录（含 PS3_GAME 的光盘根目录或 PS3_GAME 本身）"),
      });
      if (picked === null || !mountedRef.current) return;
      const result = await ps3ScanPath(picked);
      if (mountedRef.current) setScan(result);
    } catch (scanError) {
      if (mountedRef.current) setError(toErrorMessage(scanError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, []);

  const pickIsoForDecrypt = useCallback(async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择 PS3 原始 ISO"),
        defaultPath: isoPath.trim() === "" ? null : isoPath.trim(),
        filters: [{ name: tr("光盘镜像（ISO/IMG）"), extensions: ["iso", "img"] }],
      });
      if (picked !== null && mountedRef.current) setIsoPath(picked);
    } catch (pickError) {
      if (mountedRef.current) setError(toErrorMessage(pickError));
    }
  }, [isoPath]);

  const pickKeyFile = useCallback(async () => {
    const defaultDir = config?.settings.keyDir ?? null;
    try {
      const picked = await dialogPickFile({
        title: tr("选择 dkey"),
        defaultPath: keyPath.trim() !== "" ? keyPath.trim() : defaultDir,
        filters: [
          { name: "dkey", extensions: ["dkey", "bin", "txt", "key"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked !== null && mountedRef.current) setKeyPath(picked);
    } catch (pickError) {
      if (mountedRef.current) setError(toErrorMessage(pickError));
    }
  }, [config?.settings.keyDir, keyPath]);

  const pickOutputDir = useCallback(
    async (setter: (value: string) => void, title: string) => {
      try {
        const picked = await dialogPickFolder({ title });
        if (picked !== null && mountedRef.current) setter(picked);
      } catch (pickError) {
        if (mountedRef.current) setError(toErrorMessage(pickError));
      }
    },
    [],
  );

  const pickExportSource = useCallback(
    async (kind: "file" | "folder") => {
      try {
        const picked =
          kind === "file"
            ? await dialogPickFile({
                title: tr("选择解密后的 PS3 ISO（或已解密目录请用「游戏目录」）"),
                filters: [{ name: tr("光盘镜像（ISO/IMG）"), extensions: ["iso", "img"] }],
              })
            : await dialogPickFolder({
                title: tr("选择已解密的 PS3 游戏目录（光盘根目录或 PS3_GAME）"),
              });
        if (picked !== null && mountedRef.current) setExportSource(picked);
      } catch (pickError) {
        if (mountedRef.current) setError(toErrorMessage(pickError));
      }
    },
    [],
  );

  const decryptReady =
    form !== null &&
    !form.rawOnly &&
    config?.settings.rawOnly === false &&
    isoPath.trim() !== "" &&
    decryptOutputDir.trim() !== "" &&
    busy === null;

  const exportReady =
    exportSource.trim() !== "" &&
    exportOutputDir.trim() !== "" &&
    busy === null;

  const runDecrypt = useCallback(
    async (thenExport: boolean) => {
      if (!decryptReady) return;
      const taskId = newTaskId(thenExport ? "ps3-decrypt-export" : "ps3-decrypt");
      activeTaskRef.current = taskId;
      setBusy("decrypt");
      setError(null);
      setProgress(null);
      setDecryptReport(null);
      if (thenExport) setExportReport(null);
      let decryptedPath = "";
      try {
        const report = await ps3DecryptIso({
          taskId,
          inputPath: isoPath.trim(),
          outputDir: decryptOutputDir.trim(),
          keyPath: keyPath.trim(),
          confirmOwnedDisc: true,
        });
        if (!mountedRef.current) return;
        setDecryptReport(report);
        if (thenExport) {
          setBusy("export");
          const exportTaskId = newTaskId("ps3-export");
          activeTaskRef.current = exportTaskId;
          setProgress(null);
          const directory = decryptOutputDir.trim();
          const exportDir = directory.replace(/[\\/]+$/, "") + (directory.startsWith("/") ? "/" : "\\") + "exported";
          decryptedPath = report.outputPath;
          const exported = await ps3ExportGame({
            taskId: exportTaskId,
            sourcePath: report.outputPath,
            outputDir: exportDir,
            confirmOwnedDisc: true,
          });
          if (!mountedRef.current) return;
          setExportReport(exported);
          toast.push({
            source: "user",
            kind: "success",
            title: tr("解密并导出完成"),
            message: tr("已导出 {0} 个文件（{1}）到 {2}", exported.files, formatBytes(exported.totalBytes), exported.outputDir),
            detail: exported.manifestPath,
          });
        } else {
          toast.push({
            source: "user",
            kind: "success",
            title: tr("解密完成并通过 PARAM.SFO 校验"),
            message: tr("输出：{0}（TITLE_ID：{1}）", report.outputPath, report.titleId ?? tr("未读取")),
            detail: report.warnings.length > 0 ? report.warnings.join("；") : undefined,
          });
        }
      } catch (runError) {
        if (mountedRef.current) {
          // 导出失败时可以直接重试，无需再解密。保留用户已填的独立导出源。
          if (decryptedPath) setExportSource((current) => current.trim() ? current : decryptedPath);
          setError(toErrorMessage(runError));
        }
      } finally {
        activeTaskRef.current = null;
        if (mountedRef.current) {
          setBusy(null);
        }
      }
    },
    [decryptReady, decryptOutputDir, isoPath, keyPath, toast],
  );

  const runExport = useCallback(async () => {
    if (!exportReady) return;
    const taskId = newTaskId("ps3-export");
    activeTaskRef.current = taskId;
    setBusy("export");
    setError(null);
    setProgress(null);
    setExportReport(null);
    try {
      const report = await ps3ExportGame({
        taskId,
        sourcePath: exportSource.trim(),
        outputDir: exportOutputDir.trim(),
        confirmOwnedDisc: true,
      });
      if (!mountedRef.current) return;
      setExportReport(report);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("导出完成"),
        message: tr("已导出 {0} 个文件（{1}）", report.files, formatBytes(report.totalBytes)),
        detail: report.manifestPath,
      });
    } catch (exportError) {
      if (mountedRef.current) setError(toErrorMessage(exportError));
    } finally {
      activeTaskRef.current = null;
      if (mountedRef.current) {
        setBusy(null);
      }
    }
  }, [exportReady, exportOutputDir, exportSource, toast]);

  const [cancellingId, setCancellingId] = useState<string | null>(null);
  const taskId = activeTaskRef.current;
  const cancelActive = useCallback(async () => {
    if (!taskId || taskId !== activeTaskRef.current || cancellingId === taskId) return;
    setCancellingId(taskId);
    try {
      await ps3TaskCancel(taskId);
    } catch (cancelError) {
      if (mountedRef.current && activeTaskRef.current === taskId) setError(toErrorMessage(cancelError));
    } finally {
      if (mountedRef.current) setCancellingId((id) => id === taskId ? null : id);
    }
  }, [taskId, cancellingId]);

  const busyAny = busy !== null;
  const taskDrive = busy === "disc" ? normalizeDriveId(disc.drive)
    : busy === "workflow" && workflow.source === "drive" ? normalizeDriveId(workflow.drive) : null;
  const taskLabel = busy === "disc" ? tr("PS1 / PS2 备份")
    : busy === "workflow" ? `PS3 ${PHASE_LABELS[workflow.action]}`
    : busy === "decrypt" ? tr("PS3 解密") : busy === "export" ? tr("PS3 导出") : null;

  useEffect(() => {
    onActivity(taskLabel && taskId ? {
      taskId,
      drive: taskDrive,
      label: taskLabel,
      phaseLabel: progress ? PHASE_LABELS[progress.phase] ?? progress.phase : tr("准备中"),
      bytes: byteProgress(progress),
      cancelBusy: cancellingId === taskId,
      cancel: cancelActive,
    } : null);
  }, [onActivity, taskDrive, taskLabel, taskId, progress, cancellingId, cancelActive]);

  if (boundSource !== sourceId && (busy === null || busy === "load")) {
    setBoundSource(sourceId);
    if (driveView === "ps12" || driveView === "ps3") setDriveView(discView);
    setLastDiscView(discView);
    setDisc(discDefaults(drive, platform));
    setWorkflow((current) => current.source === "drive"
      ? { ...EMPTY_WORKFLOW, drive }
      : { ...current, drive, useRedump: false });
    setDiscReport((previous) => previous?.dryRun ? null : previous);
    setWorkflowReport((previous) => previous?.dryRun ? null : previous);
  }

  function changeView(next: PsView) {
    if (busyAny || view === next) return;
    if (onDiscPage) setLastDiscView(view);
    if (onReturnToLocal && (next === "files" || next === "settings")) setFileView(next);
    else setDriveView(next);
    if (config) setError(null);
    setWorkflow((current) => ({ ...current, useRedump: false }));
    setDiscReport((previous) => previous?.dryRun ? null : previous);
    setWorkflowReport((previous) => previous?.dryRun ? null : previous);
  }

  const rawOnly = config?.settings.rawOnly !== false || form?.rawOnly !== false;
  const platformLabel = scan?.platform === "ps3" ? "PlayStation 3" : tr("未知平台");

  function updateWorkflow(patch: Partial<WorkflowForm>) {
    const sourceChanged = "action" in patch || "source" in patch || "sourcePath" in patch || "drive" in patch;
    setWorkflow((current) => ({
      ...current,
      ...(sourceChanged && { useRedump: false, expectedTitleId: "", dkeyPath: "", searchKeyDir: false }),
      ...(("source" in patch || "action" in patch) && { decryptBeforeExport: false }),
      ...patch,
    }));
    setWorkflowReport(null);
  }

  async function readTitleId() {
    const drive = normalizeDriveId(workflow.drive);
    if (!drive || busyAny) return;
    setBusy("ps3Probe");
    setError(null);
    updateWorkflow({ expectedTitleId: "" });
    try {
      const { titleId } = await ps3ProbeDrive(drive);
      if (!titleId) throw new Error(tr("盘头没有有效的 TITLE_ID，请核对光盘。"));
      if (mountedRef.current) updateWorkflow({ expectedTitleId: titleId });
    } catch (probeError) {
      if (mountedRef.current) setError(toErrorMessage(probeError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }

  function updateDisc(patch: Partial<DiscForm>) {
    setDisc((current) => ({ ...current, ...patch }));
    setDiscReport(null);
  }

  async function probeDisc() {
    setBusy("discProbe");
    setError(null);
    setDiscImage(null);
    try {
      const image = await psDiscProbe(imagePath.trim());
      if (mountedRef.current) setDiscImage(image);
    } catch (probeError) {
      if (mountedRef.current) setError(toErrorMessage(probeError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }

  async function runPlatformTask(
    kind: "workflow" | "preview" | "disc" | "discPreview",
    run: (taskId: string) => Promise<void>,
  ) {
    if (busy !== null || activeTaskRef.current !== null) return;
    const taskId = newTaskId(kind === "disc" || kind === "discPreview" ? "ps-disc" : "ps3-workflow");
    activeTaskRef.current = taskId;
    setBusy(kind);
    setError(null);
    setProgress(null);
    try {
      await run(taskId);
    } catch (runError) {
      if (mountedRef.current) setError(toErrorMessage(runError));
    } finally {
      activeTaskRef.current = null;
      if (mountedRef.current) setBusy(null);
    }
  }

  function runWorkflow(request: Ps3WorkflowRequest, dryRun: boolean) {
    return runPlatformTask(dryRun ? "preview" : "workflow", async (taskId) => {
      setWorkflowReport(null);
      if (!dryRun) setWorkflow((current) => ({ ...current, useRedump: false }));
      const report = await ps3WorkflowRun(taskId, request, dryRun);
      if (mountedRef.current && activeTaskRef.current === taskId) setWorkflowReport(report);
    });
  }

  function runDisc(request: PsDiscWorkflowRequest, dryRun: boolean) {
    return runPlatformTask(dryRun ? "discPreview" : "disc", async (taskId) => {
      setDiscReport(null);
      const result = await psDiscWorkflowRun(taskId, request, dryRun);
      if (mountedRef.current) setDiscReport(result);
    });
  }

  function workflowInput(
    field: Exclude<keyof WorkflowForm, "action" | "source" | "searchKeyDir" | "useRedump" | "decryptBeforeExport">,
    label: string,
    placeholder: string,
    picker?: "file" | "folder" | "output",
  ) {
    const defaultPath = field === "dkeyPath" ? config?.settings.keyDir
      : field === "outputDir" ? config?.settings.ps3OutputRoot : null;
    return taskInput(`ps3-workflow-${field}`, workflow[field], (value) => updateWorkflow({ [field]: value }),
      label, placeholder, picker, `PS3-${workflow.action}`, defaultPath);
  }

  function discInput(field: Exclude<keyof DiscForm, "expectedPlatform">, label: string, placeholder: string, picker?: "file" | "output") {
    return taskInput(`ps-disc-${field}`, disc[field], (value) => updateDisc({ [field]: value }),
      label, placeholder, picker, "PS");
  }

  function taskInput(
    id: string, current: string, change: (value: string) => void, label: string, placeholder: string,
    picker: "file" | "folder" | "output" | undefined, outputPrefix: string, defaultPath?: string | null,
  ) {
    if (drive && (id === "ps-disc-drive" || id === "ps3-workflow-drive")) return null;
    async function pick() {
      setBusy("pick");
      setError(null);
      try {
        const path = picker === "file"
          ? await dialogPickFile({ title: label, defaultPath })
          : await dialogPickFolder({ title: picker === "output" ? tr("选择备份位置") : label, defaultPath });
        if (path === null || !mountedRef.current) return;
        change(picker === "output" ? newOutputPath(path, outputPrefix) : path);
      } catch (pickError) {
        if (mountedRef.current) setError(toErrorMessage(pickError));
      } finally {
        if (mountedRef.current) setBusy(null);
      }
    }
    return (
      <div className={picker ? "cd-field mkv-field-wide" : "cd-field"}>
        <label className="cd-field-label" htmlFor={id}>{label}</label>
        <div className="mkv-inline-row">
          <input
            id={id}
            className="cd-input mono"
            style={{ flex: 1 }}
            value={current}
            disabled={busyAny}
            spellCheck={false}
            placeholder={placeholder}
            onChange={(event) => change(event.target.value)}
          />
          {picker && (
            <button type="button" className="btn small" disabled={busyAny} onClick={() => void pick()}>
              {picker === "file" ? tr("选择文件") : tr("选择文件夹")}
            </button>
          )}
        </div>
      </div>
    );
  }

  const keyDirStatus = config?.tools.find(({ id }) => id === "keyDir");
  const ps3Settings = config && { rawOnly, keyDir: config.settings.keyDir };
  const preview = ps3Settings && workflowRequest(workflow, ps3Settings, true);
  const execution = ps3Settings && workflowRequest(workflow, ps3Settings, false);
  const discPlan = discRequest(disc);
  const allowExternalTools = config?.settings.externalToolsEnabled === true && form?.externalToolsEnabled === true;
  const needsToolAccess = config && !allowExternalTools;
  const needsDecryptAccess = rawOnly && workflowDecrypts(workflow);
  const discExecution = typeof discPlan === "string" ? discPlan
    : !allowExternalTools ? tr("执行前请在设置中允许外部工具并保存。")
    : !discReport?.dryRun ? tr("请先预演。") : approveDisc(discPlan, discReport);
  const taskProgress = (
    <div className="headless-status" aria-label={tr("PlayStation 任务进度")} role="status">
      <div className="headless-status-row">
        <span className="badge neutral">
          {taskDrive && `${formatDriveBadge(taskDrive)} · `}{taskLabel ?? tr("预演")}
        </span>
        {progress ? <TaskDetails message={progress.message} />
          : <span className="headless-status-message">{tr("正在启动…")}</span>}
        <button type="button" className="btn small ghost" disabled={!!taskId && cancellingId === taskId} onClick={() => void cancelActive()}>
          {tr("取消")}
        </button>
      </div>
      {progress && progress.totalBytes > 0 && byteProgress(progress) && (
        <progress aria-label={tr("当前阶段进度")} value={progress.processedBytes} max={progress.totalBytes} />
      )}
      <div className="headless-status-row">
        <span className="muted">
          {tr("阶段 · {0}{1}",
            progress ? PHASE_LABELS[progress.phase] ?? progress.phase : tr("准备中"),
            progress !== null && progress.totalBytes > 0 && (["wait", "probe", "verify", "keyLookup"].includes(progress.phase)
            ? ` · ${progress.processedBytes} / ${progress.totalBytes}`
            : ` · ${formatBytes(progress.processedBytes)} / ${formatBytes(progress.totalBytes)}`),
          )}
        </span>
      </div>
    </div>
  );

  return (
    <section className={onDiscPage ? "ps-panel ps-backup" : "ps-panel"} aria-label={tr("PlayStation 备份")}>
      <div className="ps-toolbar">
        {onDiscPage ? (
          <>
            <h1>{tr("备份 PlayStation 光盘")}</h1>
            <SegmentedControl underline label={tr("光盘类型")} options={DISC_VIEWS}
              value={view} disabled={busyAny} onChange={changeView} />
          </>
        ) : onReturnToLocal ? (
          <>
            <button type="button" className="btn small ghost" disabled={busyAny}
              onClick={view === "settings" ? () => changeView("files") : onReturnToLocal}>
              {view === "settings" ? tr("返回镜像工具") : tr("返回本地文件")}
            </button>
            {view === "files" && <button type="button" className="btn small ghost"
              disabled={busyAny} onClick={() => changeView("settings")}>{tr("设置")}</button>}
          </>
        ) : (
          <button type="button" className="btn small ghost" disabled={busyAny} onClick={() => changeView(lastDiscView)}>
            {tr("返回光盘备份")}
          </button>
        )}
        {view === "settings" && (
          <button type="button" className="btn small ghost" onClick={() => void load()} disabled={busyAny}>
            {busy === "load" ? tr("读取中…") : tr("刷新设置")}
          </button>
        )}
      </div>

      {config?.warning !== null && config?.warning !== undefined && (
        <div className="hint-line" role="status">
          {tr("设置警告 · {0}", config.warning)}
        </div>
      )}

      {error !== null && (
        <ErrorNote
          {...platformError(error)}
          onDismiss={() => setError(null)}
        />
      )}

      {(taskLabel || busy === "discPreview" || busy === "preview") && taskProgress}

      <div className="ps-section" hidden={view !== "ps12"} aria-label={tr("PS1 / PS2 原盘备份")}>
        <div className="mkv-form-grid">
          {discInput("drive", tr("光驱"), tr("F: 或 /dev/sr0"))}
          <label className="cd-field">
            <span className="cd-field-label">{tr("光盘平台")}</span>
            <select className="cd-select" value={disc.expectedPlatform} disabled={busyAny}
              onChange={(event) => updateDisc({ expectedPlatform: event.target.value as DiscForm["expectedPlatform"] })}>
              <option value="">{tr("自动识别")}</option><option value="ps1">PS1</option><option value="ps2">PS2</option>
            </select>
          </label>
          {discInput("outputDir", tr("保存位置"), tr("选择文件夹，自动创建备份目录"), "output")}
          <details className="mkv-field-wide">
            <summary>{tr("更多选项")}</summary>
            {discInput("expectedTitleId", tr("预期盘号（可选）"), tr("例如 SLUS-12345"))}
            {discInput("wait", tr("等待插盘（秒）"), tr("留空立即读取"))}
            {discInput("redumperPath", tr("redumper 可执行文件"), tr("留空使用托管版 b779"), "file")}
          </details>
          {needsToolAccess ? (
            <div className="mkv-inline-row mkv-field-wide">
              <span className="muted">{tr("备份需要 redumper，请在设置中开启「允许外部工具」并保存。")}</span>
              <button type="button" className="btn small" disabled={busyAny} onClick={() => changeView("settings")}>
                {tr("打开设置")}
              </button>
            </div>
          ) : (
            <div className="hint-line mkv-field-wide">
              {tr("CD 保存为 BIN/CUE，DVD 保存为 ISO。开始备份时将运行 redumper。")}
            </div>
          )}
        </div>
        <DiscResult image={discReport?.image ?? null} report={discReport} />
        <p className="hint-line">{tr("仅备份你有权处理的自有光盘。开始前请核对工具和保存位置。")}</p>
        <div className="mkv-inline-row">
          <button type="button" className={discReport?.dryRun ? "btn ghost" : "btn primary"} disabled={busyAny || typeof discPlan === "string"}
            onClick={() => { if (typeof discPlan !== "string") void runDisc(discPlan, true); }}>
            {busy === "discPreview" ? tr("检查中…") : discReport?.dryRun ? tr("重新检查") : tr("检查备份设置")}
          </button>
          {discReport?.dryRun && !needsToolAccess && (
            <button type="button" className="btn primary" disabled={busyAny || typeof discExecution === "string"}
              onClick={() => { if (typeof discExecution !== "string") void runDisc(discExecution, false); }}>
              {typeof discExecution !== "string" && discExecution.allowDownloads ? tr("下载 redumper 并备份")
                : disc.redumperPath.trim() ? tr("运行所选工具并备份") : tr("开始备份")}
            </button>
          )}
          {!busyAny && (typeof discPlan === "string" || (discReport?.dryRun && !needsToolAccess)) && typeof discExecution === "string" && (disc.outputDir || !disc.drive) && <span className="muted">{discExecution}</span>}
        </div>
      </div>

      <div className="ps-section" hidden={view !== "ps3"} aria-label={tr("PS3 光盘备份")}>
        <div className="mkv-form-grid">
          <label className="cd-field">
            <span className="cd-field-label">{tr("备份方式")}</span>
            <select
              className="cd-select"
              value={workflow.action}
              disabled={busyAny}
              onChange={(event) => {
                const action = event.target.value as Ps3WorkflowAction;
                const useDrive = action === "raw" || (action === "decrypt" && workflow.source === "directory");
                updateWorkflow({
                  action, searchKeyDir: false,
                  ...(useDrive && { source: "drive", sourcePath: "", dkeyPath: "" }),
                });
              }}
            >
              {Object.entries(WORKFLOW_ACTIONS).map(([value, label]) => (
                <option key={value} value={value}>{label}</option>
              ))}
            </select>
          </label>
          {workflow.action !== "raw" && (
            <label className="cd-field">
              <span className="cd-field-label">{tr("来源")}</span>
              <select
                className="cd-select"
                value={workflow.source}
                disabled={busyAny}
                onChange={(event) => updateWorkflow({
                  source: event.target.value as WorkflowForm["source"],
                  sourcePath: "", drive, wait: "", dkeyPath: "", searchKeyDir: false,
                })}
              >
                <option value="drive">{tr("光驱")}</option>
                <option value="iso">{tr("ISO 文件")}</option>
                {workflow.action !== "decrypt" && <option value="directory">{tr("已解密游戏目录")}</option>}
              </select>
            </label>
          )}
          {workflow.source === "drive" ? (
            workflowInput("drive", tr("光驱"), tr("例如 F: 或 /dev/sr0"))
          ) : workflow.source === "iso" ? (
            workflowInput("sourcePath", tr("源 ISO"), tr("ISO 绝对路径"), "file")
          ) : workflowInput("sourcePath", tr("游戏目录"), tr("已解密游戏的根目录"), "folder")}
          {workflowInput("outputDir", tr("保存位置"), tr("选择文件夹，自动创建备份目录"), "output")}
          <details className="mkv-field-wide">
            <summary>{tr("更多选项")}</summary>
            {workflowInput("expectedTitleId", tr("预期 TITLE_ID（可选）"), tr("例如 BCES01584"))}
            {workflow.source === "drive" && (
              <>
                <button type="button" className="btn small ghost" disabled={busyAny || !normalizeDriveId(workflow.drive)}
                  onClick={() => void readTitleId()}>{busy === "ps3Probe" ? tr("读取中…") : tr("从光驱读取 TITLE_ID")}</button>
                {workflowInput("wait", tr("等待首次插盘（秒，可选）"), tr("留空立即读盘"))}
              </>
            )}
          </details>
          {workflow.action === "export" && workflow.source !== "directory" && (
            <label className="mkv-check-row mkv-field-wide">
              <input type="checkbox" checked={workflow.decryptBeforeExport} disabled={busyAny}
                onChange={(event) => updateWorkflow({
                  decryptBeforeExport: event.target.checked, dkeyPath: "", searchKeyDir: false, useRedump: false,
                })} />
              {tr("导出前解密")}
            </label>
          )}
          {workflowDecrypts(workflow) && (
            <details className="mkv-field-wide">
              <summary>{workflow.dkeyPath.trim() ? tr("密钥 · 仅使用指定文件")
                : workflow.useRedump ? tr("密钥 · 允许联网补查")
                : workflow.searchKeyDir ? tr("密钥 · 本地目录优先")
                : tr("密钥 · 内置库离线匹配")}</summary>
              {!workflow.searchKeyDir && !workflow.useRedump && workflowInput(
                "dkeyPath", tr("指定 dkey 文件（可选）"), tr("留空使用内置密钥库"),
                "file",
              )}
              <div className="cd-field mkv-field-wide">
                {ps3Settings?.keyDir && <label className="mkv-check-row">
                  <input type="checkbox" checked={workflow.searchKeyDir} disabled={busyAny}
                    onChange={(event) => updateWorkflow({ searchKeyDir: event.target.checked, dkeyPath: "" })} />
                  {tr("先查本地目录，再查内置库（{0}）", ps3Settings.keyDir)}
                </label>}
                <label className="mkv-check-row">
                  <input type="checkbox" checked={workflow.useRedump} disabled={busyAny}
                    onChange={(event) => updateWorkflow({ useRedump: event.target.checked, dkeyPath: "" })} />
                  {tr("离线未命中时，允许本次从 Redump 下载整库（明文 HTTP，无法验证来源）")}
                </label>
                {workflow.useRedump && <span className="hint-line">{tr("不上传盘号，下载内容只在内存中匹配。检查设置时不会联网。")}</span>}
              </div>
            </details>
          )}
        </div>
        <p className="hint-line">{tr("仅备份你有权处理的自有光盘。文件将写入新目录。")}</p>
        <div className="mkv-inline-row">
          <button
            type="button"
            className="btn small primary"
            disabled={busyAny || !execution || typeof execution === "string"}
            onClick={() => {
              if (execution && typeof execution !== "string") void runWorkflow(execution, false);
            }}
          >
            {busy === "workflow" ? tr("执行中…") : workflow.action === "export" ? tr("开始导出")
              : workflow.action === "decrypt" ? tr("解密并备份") : tr("开始备份")}
          </button>
          <button
            type="button"
            className="btn small ghost"
            title={workflow.source === "drive" ? tr("检查备份设置，不会读盘或写入文件") : tr("只读取所选来源，不写入文件")}
            disabled={busyAny || !preview || typeof preview === "string"}
            onClick={() => { if (preview && typeof preview !== "string") void runWorkflow(preview, true); }}
          >
            {busy === "preview" ? tr("检查中…") : tr("检查设置")}
          </button>
          {needsDecryptAccess ? (
            <>
              <span className="muted">{PS3_HINTS.PS3_DECRYPT_DISABLED}</span>
              <button type="button" className="btn small" disabled={busyAny} onClick={() => changeView("settings")}>{tr("打开设置")}</button>
            </>
          ) : !busyAny && typeof execution === "string" && (workflow.outputDir || !workflow.drive) && (
            <span className="muted">{execution}</span>
          )}
        </div>
        {workflowReport && <WorkflowReport report={workflowReport} />}
      </div>

      <div className="ps-section" hidden={view !== "settings"}>
        <h3 className="adv-group-title">{tr("备份设置")}</h3>
        {form !== null && (
          <>
            <div className="ps-preferences">
              <label className="ps-preference">
                <input
                  id="ps3-raw-only"
                  type="checkbox"
                  role="switch"
                  checked={form.rawOnly}
                  disabled={busyAny}
                  onChange={(event) => updateForm({ rawOnly: event.target.checked })}
                />
                <span>{tr("仅允许原盘备份")}</span>
                <span className="muted">{tr("关闭后即可解密 PS3 光盘，默认使用内置密钥库离线匹配。")}</span>
              </label>
              <label className="ps-preference">
                <input
                  id="ps3-external-tools"
                  type="checkbox"
                  role="switch"
                  checked={form.externalToolsEnabled}
                  disabled={busyAny}
                  onChange={(event) => updateForm({ externalToolsEnabled: event.target.checked })}
                />
                <span>{tr("允许外部工具")}</span>
                <span className="muted">{tr("PS1 / PS2 备份会使用 redumper，开始前可核对工具来源。")}</span>
              </label>
            </div>
            <details>
              <summary>{tr("PS3 保存位置与密钥目录")}</summary>
              {taskInput("ps3-output-root", form.ps3OutputRoot, (ps3OutputRoot) => updateForm({ ps3OutputRoot }),
                tr("PS3 默认保存位置"), tr("选择备份文件夹时从这里开始"), "folder", "")}
              {taskInput("ps3-key-dir", form.keyDir, (keyDir) => updateForm({ keyDir }),
                tr("PS3 本地密钥目录（可选）"), tr("例如 D:\\ps3-keys"), "folder", "", form.keyDir.trim() || null)}
              {keyDirStatus && keyDirStatus.status !== "notConfigured" && form.keyDir.trim() === config?.settings.keyDir && (
                <p className="muted" role="status" aria-label={tr("PS3 密钥目录检测")}>
                  {KEY_DIR_STATUS_LABEL[keyDirStatus.status] ?? keyDirStatus.status}
                  {" · "}{KEY_DIR_NOTE[keyDirStatus.status] ?? keyDirStatus.note}
                </p>
              )}
              {config !== null && (
                <p className="muted">{tr("设置文件")} <span className="mono">{config.settingsPath}</span></p>
              )}
            </details>
            <div className="mkv-inline-row">
              <button
                type="button"
                className="btn primary"
                disabled={busyAny}
                onClick={() => void saveConfig()}
              >
                {busy === "save" ? tr("保存中…") : tr("保存设置")}
              </button>
            </div>

          </>
        )}
      </div>

      <div className="ps-section" hidden={view !== "files"}>
        <h3 className="adv-group-title">{tr("识别 PS1 / PS2 镜像")}</h3>
        <div className="mkv-form-grid">
          {taskInput("ps-disc-sourcePath", imagePath, (value) => {
            setImagePath(value);
            setDiscImage(null);
          }, tr("已有镜像"), tr("ISO、单轨 BIN 或 CUE"), "file", "")}
          <button type="button" className="btn small" disabled={busyAny || !imagePath.trim()} onClick={() => void probeDisc()}>
            {busy === "discProbe" ? tr("识别中…") : tr("只读识别")}
          </button>
        </div>
        <DiscResult image={discImage} report={null} />

        <h3 className="adv-group-title">{tr("识别 PS3 镜像或游戏目录")}</h3>
        <div className="mkv-inline-row">
          <button
            type="button"
            className="btn small"
            disabled={busyAny}
            onClick={() => void pickScanFile()}
          >
            {busy === "scan" ? tr("扫描中…") : tr("扫描 ISO 文件")}
          </button>
          <button
            type="button"
            className="btn small"
            disabled={busyAny}
            onClick={() => void pickScanFolder()}
          >
            {busy === "scan" ? tr("扫描中…") : tr("扫描游戏目录")}
          </button>
          {scan !== null && (
            <span className="muted">{tr("会尝试读取 PARAM.SFO；加密镜像的元数据可能受限。")}</span>
          )}
        </div>

        {scan !== null && (
          <div className="headless-status" aria-label={tr("PS3 扫描结果")}>
            <div className="headless-status-row">
              <span className={confidenceBadgeClass(scan.confidence)}>
                {CONFIDENCE_LABEL[scan.confidence] ?? scan.confidence}
              </span>
              <span className="headless-status-item">
                {tr("平台：")}<b>{platformLabel}</b>
              </span>
              {scan.titleId !== null && (
                <span className="headless-status-item">
                  TITLE_ID：<span className="mono">{scan.titleId}</span>
                </span>
              )}
              {scan.region !== null && (
                <span className="headless-status-item">{tr("地区 · {0}", scan.region)}</span>
              )}
              <span className="headless-status-item">
                {tr("元数据 · {0}", METADATA_STATUS_LABEL[scan.metadataStatus] ?? scan.metadataStatus)}
              </span>
              {scan.sizeBytes !== null && (
                <span className="headless-status-item">
                  {tr("大小 · {0}", formatBytes(scan.sizeBytes))}
                </span>
              )}
              <span className="headless-status-item">
                {tr("输入 · {0}", scan.inputKind === "isoFile" ? "raw ISO" : tr("目录"))}
              </span>
            </div>
            {scan.metadata !== null && (
              <div className="headless-status-row">
                <span className="muted">{tr("标题：")}</span>
                <span>{scan.metadata.title ?? tr("（未读到）")}</span>
                {scan.metadata.version !== null && (
                  <span className="muted">VERSION：{scan.metadata.version}</span>
                )}
                {scan.metadata.appVersion != null && (
                  <span className="muted">APP_VER：{scan.metadata.appVersion}</span>
                )}
                {scan.metadata.parentalLevel !== null && (
                  <span className="muted">{tr("家长分级 · {0}", scan.metadata.parentalLevel)}</span>
                )}
                {scan.metadata.icon0 !== null && (
                  <span className="muted">
                    ICON0：{formatBytes(scan.metadata.icon0.sizeBytes)}
                    {scan.metadata.icon0.validPng ? "（PNG）" : tr("（非 PNG，不采用）")}
                  </span>
                )}
                {scan.metadata.pic1 !== null && (
                  <span className="muted">
                    PIC1：{formatBytes(scan.metadata.pic1.sizeBytes)}
                  </span>
                )}
              </div>
            )}
            {scan.encryption !== null && (
              <div className="headless-status-row">
                <span className="muted">
                  {tr("区域数 {0} · 加密部分约 {1}", scan.encryption.regionCount, formatBytes(scan.encryption.encryptedBytes))}
                </span>

              </div>
            )}
            {scan.evidence.length > 0 && (
              <ul className="notes">
                {scan.evidence.slice(0, 6).map((evidence, index) => (
                  <li key={`${evidence.kind}-${index}`}>
                    <span className="mono">{evidence.kind}</span>：{evidence.detail}
                  </li>
                ))}
              </ul>
            )}
            {scan.warnings.length > 0 && (
              <ul className="notes">
                {scan.warnings.map((warning, index) => (
                  <li key={`scan-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            )}
            {scan.error !== null && (
              <div className="hint-line" role="alert">
                <span className="mono">{scan.error.code}</span>：{scan.error.message}
              </div>
            )}
          </div>
        )}

        <h3 className="adv-group-title">{tr("解密 / 导出")}</h3>

        {rawOnly && (
          <div className="hint-line" role="status">
            {PS3_HINTS.PS3_DECRYPT_DISABLED}
            <button type="button" className="btn small ghost" disabled={busyAny} onClick={() => changeView("settings")}>
              {tr("打开设置")}
            </button>
          </div>
        )}

        {/* ── 解密 ── */}
        <div className="mkv-form-grid">
          <div className="cd-field mkv-field-wide">
            <label className="cd-field-label" htmlFor="ps3-decrypt-iso">
              {tr("PS3 原始 ISO")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="ps3-decrypt-iso"
                type="text"
                className="cd-input mono"
                value={isoPath}
                disabled={busyAny}
                spellCheck={false}
                placeholder={tr("选择未解密的 ISO 文件")}
                onChange={(event) => setIsoPath(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() => void pickIsoForDecrypt()}
              >
                {tr("选择 ISO")}
              </button>
            </div>
          </div>

          <div className="cd-field mkv-field-wide">
            <label className="cd-field-label" htmlFor="ps3-decrypt-key">
              {tr("指定 dkey 文件（可选）")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="ps3-decrypt-key"
                type="text"
                className="cd-input mono"
                value={keyPath}
                disabled={busyAny}
                spellCheck={false}
                placeholder={tr("留空使用内置密钥库")}
                onChange={(event) => setKeyPath(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() => void pickKeyFile()}
              >
                {tr("选择 dkey")}
              </button>
            </div>
            {keyPath.trim() && <p className="mkv-card-note">{tr("支持 16 字节原始 .dkey 或 32 位十六进制文本。")}</p>}
          </div>

          <div className="cd-field mkv-field-wide">
            <label className="cd-field-label" htmlFor="ps3-decrypt-out">
              {tr("解密后保存到")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="ps3-decrypt-out"
                type="text"
                className="cd-input mono"
                value={decryptOutputDir}
                disabled={busyAny}
                spellCheck={false}
                placeholder={tr("选择已有文件夹，保存为 <原文件名>.dec.iso")}
                onChange={(event) => setDecryptOutputDir(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() =>
                  void pickOutputDir(setDecryptOutputDir, tr("选择解密 ISO 输出目录"))
                }
              >
                {tr("选择目录")}
              </button>
            </div>
          </div>
        </div>

        <div className="mkv-inline-row">
          <button
            type="button"
            className="btn small primary"
            disabled={!decryptReady}
            onClick={() => void runDecrypt(false)}
            title={tr("解密 ISO 并校验 PS3_GAME/PARAM.SFO")}
          >
            {busy === "decrypt" ? tr("解密中…") : tr("仅解密")}
          </button>
          <button
            type="button"
            className="btn small"
            disabled={!decryptReady}
            onClick={() => void runDecrypt(true)}
            title={tr("保留解密后的 ISO，将游戏文件写入同一目录下的 exported 文件夹")}
          >
            {busy === "export" ? tr("导出中…") : tr("解密并导出")}
          </button>
        </div>

        {decryptReport !== null && (
          <div className="headless-status" aria-label={tr("解密结果")}>
            <div className="headless-status-row">
              <span className="badge ok">{tr("解密成功")}</span>
              <span className="headless-status-item">
                TITLE_ID：<span className="mono">{decryptReport.titleId ?? tr("未读取")}</span>
              </span>
              <span className="headless-status-item">
                {tr("加密扇区 {0}（{1}）", decryptReport.encryptedSectors, formatBytes(decryptReport.decryptedBytes))}</span>
              <span className="headless-status-item">
                {tr("耗时 {0} 秒", Math.round(decryptReport.elapsedMs / 1000))}
              </span>
            </div>
            <div className="headless-status-row">
              <span className="muted mono">{decryptReport.outputPath}</span>
            </div>
            {decryptReport.warnings.length > 0 && (
              <ul className="notes">
                {decryptReport.warnings.map((warning, index) => (
                  <li key={`decrypt-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            )}
          </div>
        )}

        {/* ── 仅导出（已解密 ISO / 已解密目录） ── */}
        <h3 className="adv-group-title">{tr("导出")}</h3>
        <div className="mkv-form-grid">
          <div className="cd-field mkv-field-wide">
            <label className="cd-field-label" htmlFor="ps3-export-source">
              {tr("导出源")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="ps3-export-source"
                type="text"
                className="cd-input mono"
                value={exportSource}
                disabled={busyAny}
                spellCheck={false}
                placeholder={tr("选择已解密的 ISO 或游戏文件夹")}
                onChange={(event) => setExportSource(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() => void pickExportSource("file")}
              >
                {tr("选 ISO")}
              </button>
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() => void pickExportSource("folder")}
              >
                {tr("选目录")}
              </button>
            </div>
          </div>

          <div className="cd-field mkv-field-wide">
            <label className="cd-field-label" htmlFor="ps3-export-out">
              {tr("导出到")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="ps3-export-out"
                type="text"
                className="cd-input mono"
                value={exportOutputDir}
                disabled={busyAny}
                spellCheck={false}
                placeholder={tr("选择空文件夹或填写新路径")}
                onChange={(event) => setExportOutputDir(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={busyAny}
                onClick={() => void pickOutputDir(setExportOutputDir, tr("选择导出目录"))}
              >
                {tr("选择目录")}
              </button>
            </div>
            <p className="mkv-card-note">
              {tr("导出 PS3_GAME、清单和光盘上已有的 PS3_DISC.SFB。")}
            </p>
          </div>
        </div>

        <div className="mkv-inline-row">
          <button
            type="button"
            className="btn small primary"
            disabled={!exportReady}
            onClick={() => void runExport()}
          >
            {busy === "export" ? tr("导出中…") : tr("仅导出")}
          </button>
        </div>

        {exportReport !== null && (
          <div className="headless-status" aria-label={tr("导出结果")}>
            <div className="headless-status-row">
              <span className="badge ok">{tr("导出成功")}</span>
              <span className="headless-status-item">
                {tr("文件数 · {0}", exportReport.files)}
              </span>
              <span className="headless-status-item">
                {tr("合计 · {0}", formatBytes(exportReport.totalBytes))}
              </span>
              <span className="headless-status-item">
                {tr("来源类型 · {0}", exportReport.sourceKind === "iso" ? "ISO" : tr("目录"))}
              </span>
            </div>
            <div className="headless-status-row">
              <span className="muted mono">{exportReport.outputDir}</span>
            </div>
            <div className="headless-status-row">
              <span className="muted mono">{exportReport.manifestPath}</span>
            </div>
            {exportReport.warnings.length > 0 && (
              <ul className="notes">
                {exportReport.warnings.map((warning, index) => (
                  <li key={`export-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            )}
          </div>
        )}
      </div>

      <details hidden={view !== "settings"}>
        <summary>{tr("平台能力与限制")}</summary>
        {config !== null && (
          <div className="headless-status" aria-label={tr("平台能力矩阵")}>
            {config.platforms.map((entry) => (
              <div key={entry.platform} className="headless-status-row">
                <span className="headless-status-item">
                  <b>{entry.platform === "xbox" ? tr("Xbox（原版）") : entry.label}</b>
                </span>
                <span className="badge neutral">
                  {entry.status === "experimental" ? tr("实验性") : entry.status === "planned" ? tr("规划中") : entry.status}
                </span>
                {(Object.keys(CAPABILITY_LABELS) as (keyof PlatformCapabilitiesDto)[]).map((key) => {
                  const capability = entry.capabilities[key];
                  return (
                    <span
                      key={key}
                      className={capabilityBadgeClass(capability.state)}
                      title={capabilityNote(entry.platform, key, capability.note)}
                    >
                      {CAPABILITY_LABELS[key]}：{CAPABILITY_STATE_LABEL[capability.state] ?? capability.state}
                    </span>
                  );
                })}
              </div>
            ))}
          </div>
        )}
      </details>
      {onDiscPage && (
        <div className="ps-links">
          {TOOL_VIEWS.map((option) => (
            <button key={option.id} type="button" disabled={busyAny} onClick={() => changeView(option.id)}>
              {option.label}
            </button>
          ))}
        </div>
      )}
      {view === "settings" && config && (
        <p className="ps-legal" role="note">
          {tr(config.legalNotice || "仅限自有光盘的个人备份，请遵守当地法律和授权条款。密钥不会写入日志或备份。")}
        </p>
      )}
    </section>
  );
}
