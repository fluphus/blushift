import { driveTestOutcome } from "../../lib/driveHardware";
import { leaseKindLabel } from "../../lib/format";
import { labels, tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { formatElapsedMs } from "../../lib/bdrip";
import {
  describeMakemkvCliError,
  makemkvBoolLabel,
  makemkvDriveLetters,
  makemkvDriveListEntryLabel,
  makemkvLibreDriveStatusLabel,
  makemkvRawKindLabel,
  makemkvRawOutcomeLabel,
  makemkvSdfSectionLabel,
} from "../../lib/makemkv-cli";
import {
  discLeaseSnapshot,
  driveSelfTest,
  driveStandardInfo,
  makemkvCliRunCancel,
  makemkvDriveDetails,
  toErrorMessage,
} from "../../lib/ipc";
import {
  getSelectedDrive,
  normalizeSelectedDrive,
  setSelectedDrive,
  useSelectedDrive,
} from "../../lib/selectedDrive";
import type {
  DriveSelfTestDto,
  DriveStandardInfoDto,
  MakemkvCliDriveDto,
  MakemkvCliDrivesDto,
  MakemkvDriveDetailsDto,
  MakemkvDriveListEntryDto,
  MakemkvDriveSdfInfoDto,
} from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import { MakemkvCopyButton } from "./MakemkvCopyButton";

export interface MakemkvDriveDetailsCardProps {
  /** MakeMKV 光驱列表（隐藏 `list` 结果；作为批量读取「所有可用盘」的来源）。 */
  drives: MakemkvCliDriveDto[];
  /**
   * 刷新 MakeMKV 光驱列表（`makemkv_cli_drives`；按钮/自动批量读取前先刷新）。
   * 返回最新列表；失败返回 `null`（由列表卡片展示错误）。不传则不显示刷新按钮。
   */
  onRefreshDrives?: () => Promise<MakemkvCliDrivesDto | null>;
  /** 光驱列表刷新中（禁用刷新按钮/等待自动读取）。 */
  drivesBusy?: boolean;
}

/** 卡片内一行只读字段（自检区域使用；缺失如实标注，不猜测）。 */
function FieldRow({ label, value, mono = false }: { label: string; value: string; mono?: boolean }) {
  return (
    <div className="kv-row">
      <dt>{label}</dt>
      <dd className={mono ? "mono" : undefined}>{value}</dd>
    </div>
  );
}

/** `null`/空串统一显示 `Unknown`（不猜测、不隐藏）。 */
function textOrUnknown(value: string | number | null | undefined): string {
  if (value === null || value === undefined) return tr("未知");
  const text = String(value).trim();
  return text === "" ? tr("未知") : text;
}

/** 单字节十六进制（`null` = 未读到）。 */
function hexByte(value: number | null | undefined): string {
  return value === null || value === undefined
    ? tr("未知")
    : `0x${value.toString(16).padStart(2, "0").toUpperCase()}`;
}

/** `f -l` 选中条目摘要（身份链 = 补充信息；缺失字段不补造）。 */
function listEntryFor(
  dto: MakemkvDriveDetailsDto,
  selected: string | null,
): MakemkvDriveListEntryDto | null {
  if (selected === null) return null;
  const letter = selected.length === 2 && selected.endsWith(":") ? selected[0].toUpperCase() : null;
  return (
    dto.drives.find((entry) => entry.driveLetter !== null && entry.driveLetter === letter) ??
    dto.drives.find((entry) => entry.devicePath === selected || entry.rawId === selected) ??
    null
  );
}

/** 硬件信息条中的一格。 */
interface HardwareCell {
  label: string;
  value: string;
  mono?: boolean;
}

/**
 * 单条「光驱硬件信息」大条：把 SCSI / AACS-MKB / UDF 与 MakeMKV SDF 字段合并为同一组
 * 只读单元格（不再分成三块，也没有逐项免责声明）。缺失值一律 `Unknown`。
 */
function HardwareBar({
  drive,
  dto,
  info,
  listEntry,
}: {
  drive: string;
  dto: DriveStandardInfoDto;
  info: MakemkvDriveSdfInfoDto | null;
  listEntry: MakemkvDriveListEntryDto | null;
}) {
  const scsi = dto.scsi;
  const mkb = dto.mkb;
  const udf = dto.udf;
  const udfVolumeBytes = udf?.volumeTotalBytes ?? null;
  const model =
    scsi !== null
      ? [scsi.inquiry.vendor, scsi.inquiry.product, scsi.inquiry.revision]
          .map((part) => textOrUnknown(part))
          .join(" / ")
      : listEntry !== null
        ? makemkvDriveListEntryLabel(listEntry)
        : tr("未知");
  const sdfAbility =
    info === null
      ? tr("未知")
      : [
          `${tr("DVD 全区")} ${makemkvBoolLabel(info.dvdAllRegions)}`,
          `${tr("BD 原始数据读取")} ${makemkvBoolLabel(info.bdRawDataRead)}`,
          `${tr("BD 原始元数据读取")} ${makemkvBoolLabel(info.bdRawMetadataRead)}`,
          tr("不限速 {0}", makemkvBoolLabel(info.unrestrictedReadSpeed)),
        ].join(" · ");

  const cells: HardwareCell[] = [
    { label: tr("光驱"), value: `${drive}:`, mono: true },
    { label: tr("机型"), value: model, mono: scsi !== null },
    { label: tr("序列号"), value: textOrUnknown(scsi?.serial ?? listEntry?.serial), mono: true },
    {
      label: tr("固件版本"),
      value: textOrUnknown(scsi?.firmwareVersion ?? info?.firmwareVersion),
      mono: true,
    },
    { label: tr("固件日期"), value: textOrUnknown(scsi?.firmwareDate), mono: true },
    { label: tr("驱动器平台"), value: textOrUnknown(info?.drivePlatform), mono: true },
    {
      label: tr("LibreDrive 状态（实际）"),
      value: makemkvLibreDriveStatusLabel(info?.status ?? null),
      mono: info?.status !== null && info?.status !== undefined,
    },
    {
      label: tr("LibreDrive 模板状态"),
      value: makemkvLibreDriveStatusLabel(info?.templateStatus ?? null),
      mono: info?.templateStatus !== null && info?.templateStatus !== undefined,
    },
    { label: tr("SDF.bin 版本"), value: textOrUnknown(info?.sdfBinVersion), mono: true },
    { label: tr("SDF 能力"), value: sdfAbility },
    {
      label: tr("当前配置（profile）"),
      value: textOrUnknown(scsi?.currentProfileName ?? scsi?.currentProfile),
      mono: true,
    },
    {
      label: tr("盘类型 / 层数"),
      value:
        scsi !== null && scsi.discType !== null && scsi.layerCount !== null
          ? `${textOrUnknown(scsi.discType)} / ${scsi.layerCount}`
          : tr("未知"),
    },
    { label: tr("数据容量（READ CAPACITY）"), value: textOrUnknown(scsi?.guiSizeLabel), mono: true },
    { label: tr("卷标签"), value: textOrUnknown(udf?.volumeLabel), mono: true },
    { label: tr("光盘时间戳"), value: textOrUnknown(udf?.recordingTimestamp), mono: true },
    {
      label: tr("UDF 可见卷空间"),
      value: udfVolumeBytes !== null ? `${udfVolumeBytes} B` : tr("未知"),
      mono: true,
    },
    { label: tr("最高 AACS 版本"), value: textOrUnknown(dto.highestAacs.value), mono: true },
    { label: tr("MKB 版本"), value: mkb !== null ? textOrUnknown(mkb.version) : tr("未知"), mono: true },
    {
      label: tr("AACS 保护版本"),
      value: textOrUnknown(mkb?.aacsProtectionVersion),
      mono: true,
    },
    { label: tr("保护串"), value: textOrUnknown(mkb?.protection), mono: true },
    { label: tr("总线加密（驱动器）"), value: hexByte(scsi?.aacs?.busEncryptionFlags), mono: true },
    {
      label: tr("总线加密（光盘）"),
      value: hexByte(mkb?.contentCert?.busEncryptionFlags),
      mono: true,
    },
    { label: tr("内容类别"), value: textOrUnknown(mkb?.contentCert?.categoryLabel), mono: true },
    { label: tr("查询时间（UTC）"), value: textOrUnknown(dto.queriedAt), mono: true },
  ];

  return (
    <dl className="hw-info-bar" aria-label={tr("光驱 {0}: 硬件信息", drive)}>
      {cells.map((cell, index) => (
        <div className="hw-info-cell" key={index}>
          <dt>{cell.label}</dt>
          <dd className={cell.mono ? "mono" : undefined}>{cell.value}</dd>
        </div>
      ))}
    </dl>
  );
}

/** R135：`supported` 三态文案（null = 未判定，**不得**显示为“不支持”）。 */
function selfTestSupportedLabel(supported: boolean | null): string {
  if (supported === true) return tr("支持");
  if (supported === false) return tr("不支持");
  return tr("未判定");
}

/** R135：自检结果可复制文本（原始 CDB/Sense/耗时；诊断用）。 */
function selfTestCopyText(dto: DriveSelfTestDto): string {
  const hexByte = (value: number) => `0x${value.toString(16).toUpperCase().padStart(2, "0")}`;
  const lines = [
    tr("驱动器自检（SCSI SEND DIAGNOSTIC） {0}:", dto.drive),
    `status=${dto.status}`,
    `statusLabel=${dto.statusLabel}`,
    `supported=${dto.supported === null ? tr("未判定") : String(dto.supported)}`,
    `senseKey=${dto.senseKey === null ? "null" : hexByte(dto.senseKey)}`,
    `senseCode=${dto.senseCode ?? "null"}`,
    `scsiStatus=${dto.scsiStatus === null ? "null" : hexByte(dto.scsiStatus)}`,
    `elapsedMs=${dto.elapsedMs}`,
    `timeoutSeconds=${dto.timeoutSeconds}`,
    `message=${dto.message}`,
    `inquiry=${dto.inquiry === null ? "null" : `${dto.inquiry.vendor} ${dto.inquiry.model} ${dto.inquiry.revision}（isOptical=${dto.inquiry.isOptical}）`}`,
    `sendDiagnosticCdb=${dto.raw.sendDiagnosticCdb}`,
    `inquiryHex=${dto.raw.inquiryHex}`,
    `sendDiagnosticSenseHex=${dto.raw.sendDiagnosticSenseHex ?? "null"}`,
    `requestSenseHex=${dto.raw.requestSenseHex ?? "null"}`,
    `error=${dto.error === null ? "null" : `${dto.error.code}: ${dto.error.message}${dto.error.detail === null ? "" : `（${dto.error.detail}）`}`}`,
  ];
  if (dto.notes.length > 0) {
    lines.push("notes:");
    for (const note of dto.notes) lines.push(`- ${note.code}: ${note.message}`);
  }
  return lines.join("\n");
}

/** R135「驱动器 SCSI 自检」结果展示（状态/支持边界/Sense/原始证据；可复制）。 */
function SelfTestFields({ dto }: { dto: DriveSelfTestDto }) {
  return (
    <div className="mkv-drive-standard">
      <div className="mkv-drive-meta" role="status">
        <span className={`badge ${driveTestOutcome(dto.status).tone}`}>{dto.status}</span>
        <span className="badge neutral">{selfTestSupportedLabel(dto.supported)}</span>
        <span className="muted">
          {tr("耗时 {0} · 超时 {1} 秒 · SCSI 状态 {2}",
            formatElapsedMs(dto.elapsedMs),
            dto.timeoutSeconds,
            dto.scsiStatus === null ? tr("未知") : `0x${dto.scsiStatus.toString(16).toUpperCase().padStart(2, "0")}`,
          )}
        </span>
      </div>
      <dl className="kv mkv-progress-kv" aria-label={tr("SCSI 自检字段")}>
        <FieldRow label={tr("状态说明")} value={driveTestOutcome(dto.status).label} />
        <FieldRow label={tr("结论/原因")} value={dto.message} />
        <FieldRow
          label="Sense Key / Sense Code"
          value={`${dto.senseKey === null ? tr("未知") : `0x${dto.senseKey.toString(16).toUpperCase().padStart(2, "0")}`} / ${dto.senseCode ?? tr("未知")}`}
          mono
        />
        <FieldRow
          label={tr("INQUIRY 身份")}
          value={
            dto.inquiry === null
              ? tr("未读取（已取消或权限组件不可用）")
              : tr("{0} / {1} / {2}（光驱={3}）", dto.inquiry.vendor, dto.inquiry.model, dto.inquiry.revision, dto.inquiry.isOptical ? tr("是") : tr("否"))
          }
          mono
        />
        <FieldRow label="SEND DIAGNOSTIC CDB" value={dto.raw.sendDiagnosticCdb === "" ? tr("未发送") : dto.raw.sendDiagnosticCdb} mono />
      </dl>
      {dto.notes.length > 0 && (
        <ul className="notes">
          {dto.notes.map((note) => (
            <li key={note.code}>
              <span className="mono">{note.code}</span>：{note.message}
            </li>
          ))}
        </ul>
      )}
      {dto.error !== null && (
        <div className="mkv-terminal-note" role="note">
          {tr("自检未完成：")}<span className="mono">{dto.error.code}</span> — {dto.error.message}
          {dto.error.detail !== null && <>（{dto.error.detail}）</>}
        </div>
      )}
      <details className="mkv-stream">
        <summary>{tr("自检原始证据（INQUIRY / Sense HEX，可复制；诊断用）")}</summary>
        <div className="mkv-stream-actions">
          <MakemkvCopyButton text={selfTestCopyText(dto)} label={tr("驱动器 SCSI 自检结果")} />
        </div>
        <pre className="mkv-command-line">{[
          `SEND DIAGNOSTIC CDB: ${dto.raw.sendDiagnosticCdb === "" ? tr("（未发送）") : dto.raw.sendDiagnosticCdb}`,
          `INQUIRY: ${dto.raw.inquiryHex === "" ? tr("（未读取）") : dto.raw.inquiryHex}`,
          `SEND DIAGNOSTIC SENSE: ${dto.raw.sendDiagnosticSenseHex ?? tr("（无 CHECK CONDITION）")}`,
          `REQUEST SENSE: ${dto.raw.requestSenseHex ?? tr("（未读取）")}`,
        ].join("\n")}</pre>
      </details>
    </div>
  );
}

/* ─── 「获取光驱信息」批量读取（本页单飞；多驱竞态语义与硬件页一致）─── */

type InfoBatchPhase = "list" | "standard" | "libre";

const INFO_BATCH_PHASE_LABEL: Record<InfoBatchPhase, string> = labels({
  list: "刷新 MakeMKV 光驱列表",
  standard: "SCSI/MKB/UDF 规格",
  libre: "MakeMKV LibreDrive",
});

interface InfoBatchState {
  running: boolean;
  total: number;
  finished: number;
  skipped: number;
  failed: number;
  currentDrive: string | null;
  currentIndex: number;
  phase: InfoBatchPhase;
  skippedDrives: string[];
  failedDrives: string[];
  message: string | null;
}

type InfoReadOutcome =
  | { outcome: "done" }
  | { outcome: "skipped"; reason: string }
  | { outcome: "failed"; failures: string[] }
  | { outcome: "dropped" };

/** 盘符归一化：`G` / `G:` / `g` → `G`；其它输入（设备路径等）保留大写原样。 */
function normalizeDriveKey(raw: string): string {
  const trimmed = raw.trim().toUpperCase();
  if (trimmed === "") return "";
  const letter = trimmed.replace(/\:+$/, "");
  return letter.length === 1 && /^[A-Z]$/.test(letter) ? letter : trimmed;
}

function omitInfoKey<T>(record: Record<string, T>, key: string): Record<string, T> {
  if (!(key in record)) return record;
  const next = { ...record };
  delete next[key];
  return next;
}

function describeInfoBatch(batch: InfoBatchState | null): string | null {
  if (batch === null) return null;
  if (batch.running) {
    if (batch.currentDrive !== null) {
      return tr("正在读取 {0}: ({1}/{2}) · {3}", batch.currentDrive, batch.currentIndex, batch.total, INFO_BATCH_PHASE_LABEL[batch.phase]);
    }
    return INFO_BATCH_PHASE_LABEL[batch.phase];
  }
  if (batch.total === 0) return tr("未检测到可用光驱");
  const parts = [tr("完成 {0}/{1}，跳过 {2}", batch.finished, batch.total, batch.skipped)];
  if (batch.failed > 0) parts.push(tr("失败 {0}（{1}）", batch.failed, batch.failedDrives.join("、")));
  if (batch.skippedDrives.length > 0) parts.push(tr("占用中：{0}", batch.skippedDrives.join("、")));
  if (batch.message !== null) parts.push(batch.message);
  return parts.join(" · ");
}

/**
 * 驱动器硬件信息（单条大条 · 自动读取所有可用光驱）。
 *
 * 「获取光驱信息」/自动读取共用同一批量函数：
 * 1. 先刷新 MakeMKV `list`（按钮路径必须刷新；自动路径使用已刷新的列表）；
 * 2. 对列表中**所有可用盘**依次读取（顺序执行，避免两个工具同时打开同一光驱）：
 *    a. `drive_standard_info`：SCSI/MKB/UDF 只读字段（SCSI 需管理员 helper，首次可能弹 UAC）；
 *    b. `makemkvcon f -l` + `f -d <drive> --info`：SDF/LibreDrive 字段；
 * 3. 结果按盘保存，当前选中盘展示对应结果；单盘失败/租约占用不阻塞其它盘。
 *
 * 多驱竞态（本页独立实现，语义与硬件页一致；跨页由后端 CLI 单槽位 + 每盘 probe 租约兜底）：
 * - 全局单飞：同一时刻只跑一个批量任务，按钮连点/自动重入被 ref 挡住；
 * - 每盘 seq token：旧请求迟到结果直接丢弃，不覆盖新结果；
 * - 每盘/每阶段读前检查最新租约（`disc_lease_snapshot`）：播放/抓取/探测占用则跳过并标注；
 * - 盘从列表消失：跳过且不写死结果。
 *
 * 自检（SEND DIAGNOSTIC）仍需显式点击，绝不自动执行。
 */
export function MakemkvDriveDetailsCard({
  drives,
  onRefreshDrives,
  drivesBusy = false,
}: MakemkvDriveDetailsCardProps) {
  const toast = useToast();
  const mountedRef = useRef(true);
  const driveLetters = makemkvDriveLetters(drives);
  const drivesRef = useRef(drives);
  drivesRef.current = drives;
  /** 批量读取全局单飞（本页内不允许重叠；跨页由后端 CLI 单槽位/每盘租约拒绝）。 */
  const batchRunningRef = useRef(false);
  /** 批次 generation：新批次递增，旧批次迟到结果作废。 */
  const batchIdRef = useRef(0);
  /** 每盘 seq token：同盘新读取作废旧读取。 */
  const seqByDriveRef = useRef<Record<string, number>>({});
  /** 自动批量读取去重键（可用盘集合）；避免 render 抖动重复自动读取。 */
  const autoBatchKeyRef = useRef("");
  /** 批量进行中收到的自动请求只保留一次，本批结束后补跑（仍走单飞）。 */
  const pendingAutoRef = useRef(false);
  const runInfoBatchRef = useRef<((reason: "manual" | "auto") => Promise<void>) | null>(null);
  /** 首次 list 刷新是否已结束：避免本卡自动读取与页面挂载时的 `makemkv_cli_drives` 争抢 CLI 单槽位。 */
  const sawDrivesBusyRef = useRef(false);
  const initialRefreshDoneRef = useRef(false);

  const [driveDraft, setDriveDraft] = useState<string>(() => getSelectedDrive() ?? "");
  /**
   * D12：当前光驱以全应用唯一 store（localStorage + useSyncExternalStore）为准；本卡只保留
   * 一个**输入草稿**，用于保留「可手动填写」的逐字符编辑（半成品如 `F:` / 非法输入由既有
   * 校验提示），合法盘符/清空写入时立即同步全局 store，store 被其它页改变时草稿跟随。
   */
  const selectedDrive = useSelectedDrive();
  const lastSelectedRef = useRef<string | null>(selectedDrive);
  useEffect(() => {
    if (lastSelectedRef.current === selectedDrive) return;
    lastSelectedRef.current = selectedDrive;
    setDriveDraft(selectedDrive ?? "");
  }, [selectedDrive]);
  /** 输入变化：合法盘符/清空立即写全局 store；无效中间输入只留草稿等待修正（不清空选择）。 */
  const changeDriveDraft = useCallback((raw: string) => {
    setDriveDraft(raw);
    const normalized = normalizeSelectedDrive(raw);
    if (normalized !== null) {
      lastSelectedRef.current = normalized;
      setSelectedDrive(normalized);
    } else if (raw.trim() === "") {
      lastSelectedRef.current = null;
      setSelectedDrive(null);
    }
  }, []);
  const [standardByDrive, setStandardByDrive] = useState<Record<string, DriveStandardInfoDto>>({});
  const [standardErrorByDrive, setStandardErrorByDrive] = useState<Record<string, string>>({});
  const [resultByDrive, setResultByDrive] = useState<Record<string, MakemkvDriveDetailsDto>>({});
  const [errorByDrive, setErrorByDrive] = useState<Record<string, string>>({});
  const [cancelBusy, setCancelBusy] = useState(false);
  const [batch, setBatch] = useState<InfoBatchState | null>(null);
  // R135：SCSI 自检（只读诊断；显式按钮触发，绝不自动执行）；结果按盘保存。
  const [selfTestByDrive, setSelfTestByDrive] = useState<Record<string, DriveSelfTestDto>>({});
  const [selfTestBusy, setSelfTestBusy] = useState(false);
  const [selfTestErrorByDrive, setSelfTestErrorByDrive] = useState<Record<string, string>>({});

  const batchRunning = batch?.running ?? false;
  const hardwareBusy = batchRunning;
  const batchLine = describeInfoBatch(batch);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 无全局选择时，用当前可用盘自动带出首个盘符（写全局 store）；已有选择时尊重其它页
  // 的选择（即便不在 MakeMKV 列表里也不抢改）。不触发任何读取/UAC。
  useEffect(() => {
    if (selectedDrive !== null || driveLetters.length === 0) return;
    setSelectedDrive(driveLetters[0]);
  }, [driveLetters, selectedDrive]);

  /** 当前盘符归一化 key（按盘状态表键）：`G:` → `G`。 */
  const driveKey = normalizeDriveKey(driveDraft);
  /** 盘符展示形式：`G` / `G:` → `G:`（非法输入保持原样）。 */
  const driveDisplay = driveKey === "" ? "" : driveKey.length === 1 ? `${driveKey}:` : driveKey;

  const standard = driveKey !== "" ? (standardByDrive[driveKey] ?? null) : null;
  const standardError = driveKey !== "" ? (standardErrorByDrive[driveKey] ?? null) : null;
  const result = driveKey !== "" ? (resultByDrive[driveKey] ?? null) : null;
  const error = driveKey !== "" ? (errorByDrive[driveKey] ?? null) : null;
  const selfTest = driveKey !== "" ? (selfTestByDrive[driveKey] ?? null) : null;
  const selfTestError = driveKey !== "" ? (selfTestErrorByDrive[driveKey] ?? null) : null;

  /** 读前租约门禁：取**最新**快照（本页自己的 probe 租约在上一阶段结束时已释放，不会误判自己）。 */
  const leaseHolder = useCallback(async (letter: string): Promise<string | null> => {
    try {
      const snapshot = await discLeaseSnapshot();
      const hit = snapshot.find((lease) => lease.drive === letter);
      return hit !== undefined ? leaseKindLabel(hit.kind) : null;
    } catch {
      return null;
    }
  }, []);

  /**
   * 读取单盘信息（标准规格 → MakeMKV 详情），返回结果供批量统计。
   * 每阶段前检查该盘租约；盘已不在可用集合则丢弃；旧 seq 结果不写入。
   */
  const readDriveInfo = useCallback(
    async (
      letter: string,
      batchId: number,
      available: ReadonlySet<string>,
    ): Promise<InfoReadOutcome> => {
      const seq = (seqByDriveRef.current[letter] ?? 0) + 1;
      seqByDriveRef.current[letter] = seq;
      const isLatest = () =>
        mountedRef.current && batchIdRef.current === batchId && seqByDriveRef.current[letter] === seq;
      const failures: string[] = [];
      const notePhase = (phase: InfoBatchPhase) => {
        setBatch((prev) => (prev !== null && prev.running ? { ...prev, phase } : prev));
      };
      const gate = async (): Promise<"ok" | "skip" | "drop"> => {
        if (!isLatest() || !available.has(letter)) return "drop";
        const holder = await leaseHolder(letter);
        if (!isLatest() || !available.has(letter)) return "drop";
        if (holder !== null) return "skip";
        return "ok";
      };

      // 阶段 1/2：标准 SCSI/MKB/UDF 规格
      if (!available.has(letter)) return { outcome: "dropped" };
      if ((await gate()) !== "ok") {
        if (!isLatest()) return { outcome: "dropped" };
        return { outcome: "skipped", reason: tr("光驱占用中（已跳过）") };
      }
      notePhase("standard");
      try {
        const dto = await driveStandardInfo(letter);
        if (!isLatest()) return { outcome: "dropped" };
        setStandardByDrive((map) => ({ ...map, [letter]: dto }));
        setStandardErrorByDrive((map) => omitInfoKey(map, letter));
        // 后端探测中途遇到同盘租约冲突不 reject，而是 scsiError=DRIVE_BUSY：跳过剩余阶段。
        if (dto.scsiError !== null && dto.scsiError.code === "DRIVE_BUSY") {
          return { outcome: "skipped", reason: tr("读取中（光驱忙）") };
        }
      } catch (readError) {
        if (!isLatest()) return { outcome: "dropped" };
        failures.push("SCSI/MKB/UDF");
        setStandardErrorByDrive((map) => ({ ...map, [letter]: toErrorMessage(readError) }));
      }

      // 阶段 2/2：MakeMKV f -l + f --info（LibreDrive/SDF）
      if (!available.has(letter)) return { outcome: "dropped" };
      if ((await gate()) !== "ok") {
        if (!isLatest()) return { outcome: "dropped" };
        return { outcome: "skipped", reason: tr("光驱占用中（已跳过）") };
      }
      notePhase("libre");
      try {
        const dto = await makemkvDriveDetails(letter);
        if (!isLatest()) return { outcome: "dropped" };
        setResultByDrive((map) => ({ ...map, [letter]: dto }));
        setErrorByDrive((map) => omitInfoKey(map, letter));
      } catch (readError) {
        if (!isLatest()) return { outcome: "dropped" };
        failures.push("LibreDrive");
        setErrorByDrive((map) => ({ ...map, [letter]: toErrorMessage(readError) }));
      }
      return failures.length > 0 ? { outcome: "failed", failures } : { outcome: "done" };
    },
    [leaseHolder],
  );

  /**
   * 「获取光驱信息」/自动读取共用批量函数（本页全局单飞）：
   * 手动：先刷新 MakeMKV 光驱列表，再读所有可用盘；自动：直接读当前列表（列表刷新由页面负责，
   * 避免与页面挂载时的 `list` 枚举争抢 CLI 单槽位）。批量中收到自动请求不重叠启动。
   */
  const runInfoBatch = useCallback(
    async (reason: "manual" | "auto") => {
      if (batchRunningRef.current) {
        if (reason === "auto") {
          pendingAutoRef.current = true;
        } else {
          toast.push({
            source: "user",
            kind: "info",
            title: tr("正在读取光驱信息"),
            message: tr("批量读取进行中，请等本轮结束后再试。"),
          });
        }
        return;
      }
      batchRunningRef.current = true;
      const batchId = batchIdRef.current + 1;
      batchIdRef.current = batchId;
      const isLatestBatch = () => mountedRef.current && batchIdRef.current === batchId;
      let total = 0;
      let finished = 0;
      let skipped = 0;
      let failed = 0;
      let processedKey = "";
      const skippedDrives: string[] = [];
      const failedDrives: string[] = [];
      setBatch({
        running: true,
        total: 0,
        finished: 0,
        skipped: 0,
        failed: 0,
        currentDrive: null,
        currentIndex: 0,
        phase: "list",
        skippedDrives: [],
        failedDrives: [],
        message: null,
      });

      try {
        let availableDrives: MakemkvCliDriveDto[] = drivesRef.current;
        if (reason === "manual" && onRefreshDrives !== undefined) {
          const refreshed = await onRefreshDrives();
          if (!isLatestBatch()) return;
          if (refreshed !== null) {
            availableDrives = refreshed.drives;
            drivesRef.current = refreshed.drives;
          }
        }
        if (!isLatestBatch()) return;
        const letters = makemkvDriveLetters(availableDrives);
        const available = new Set(letters);
        total = letters.length;
        processedKey = letters.join(",");
        setBatch((prev) =>
          prev !== null
            ? {
                ...prev,
                total,
                message: letters.length === 0 ? tr("未检测到可用光驱") : null,
              }
            : prev,
        );
        for (let index = 0; index < letters.length; index += 1) {
          if (!isLatestBatch()) return;
          const letter = letters[index];
          setBatch((prev) =>
            prev !== null ? { ...prev, currentDrive: letter, currentIndex: index + 1 } : prev,
          );
          const readOutcome = await readDriveInfo(letter, batchId, available);
          if (!isLatestBatch()) return;
          if (readOutcome.outcome === "done") {
            finished += 1;
          } else if (readOutcome.outcome === "skipped") {
            skipped += 1;
            skippedDrives.push(`${letter}:（${readOutcome.reason}）`);
          } else if (readOutcome.outcome === "failed") {
            failed += 1;
            failedDrives.push(`${letter}:（${readOutcome.failures.join("、")}）`);
          } else {
            // 盘已从可用集合消失：不写结果，仅计入跳过统计（诚实提示）。
            skipped += 1;
            skippedDrives.push(tr("{0}:（光驱已移除，已忽略）", letter));
          }
          setBatch((prev) =>
            prev !== null
              ? {
                  ...prev,
                  finished,
                  skipped,
                  failed,
                  skippedDrives: [...skippedDrives],
                  failedDrives: [...failedDrives],
                }
              : prev,
          );
        }
      } catch (readError) {
        if (isLatestBatch()) {
          setBatch((prev) =>
            prev !== null ? { ...prev, message: tr("读取失败：{0}", toErrorMessage(readError)) } : prev,
          );
          if (reason === "manual") toast.pushError(tr("获取光驱信息失败"), readError, undefined, "user");
        }
      } finally {
        batchRunningRef.current = false;
        // 手动批量已按最新列表读过一轮：同步自动去重键，避免列表刷新后自动又重复读一遍。
        if (reason === "manual" && processedKey !== "") autoBatchKeyRef.current = processedKey;
        if (isLatestBatch()) {
          const summaryState: InfoBatchState = {
            running: false,
            total,
            finished,
            skipped,
            failed,
            currentDrive: null,
            currentIndex: 0,
            phase: "standard",
            skippedDrives: [...skippedDrives],
            failedDrives: [...failedDrives],
            message: null,
          };
          const summary = describeInfoBatch(summaryState);
          setBatch((prev) =>
            prev !== null
              ? {
                  ...prev,
                  running: false,
                  currentDrive: null,
                  currentIndex: 0,
                  finished,
                  skipped,
                  failed,
                  skippedDrives: [...skippedDrives],
                  failedDrives: [...failedDrives],
                }
              : prev,
          );
          if (reason === "manual") {
            if (total === 0) {
              toast.push({
                source: "user",
                kind: "warn",
                title: tr("获取光驱信息：未检测到可用光驱"),
                message: tr("已刷新 MakeMKV 光驱列表；接入光驱后可再次点击「获取光驱信息」。"),
              });
            } else {
              toast.push({
                source: "user",
                kind: failed + skipped > 0 ? "warn" : "success",
                title: tr("获取光驱信息完成"),
                message: summary ?? tr("完成 {0}/{1}，跳过 {2}", finished, total, skipped),
              });
            }
          }
        }
        // 批量进行中收到的自动请求：本批结束后补跑一轮（仍走本页单飞）。
        const pending = pendingAutoRef.current;
        pendingAutoRef.current = false;
        if (pending && mountedRef.current) {
          void runInfoBatchRef.current?.("auto");
        }
      }
    },
    [onRefreshDrives, readDriveInfo, toast],
  );
  runInfoBatchRef.current = runInfoBatch;

  // 自动读取：等页面首次 `makemkv_cli_drives` 刷新结束（drivesBusy 回落）后，再对**所有可用盘**
  // 走同一批量函数。不使用定时器；批量进行中的自动请求由单飞挡住，不重叠启动。
  useEffect(() => {
    if (drivesBusy) {
      sawDrivesBusyRef.current = true;
      return;
    }
    if (sawDrivesBusyRef.current) initialRefreshDoneRef.current = true;
    if (!initialRefreshDoneRef.current) return;
    if (driveLetters.length === 0) return;
    const key = driveLetters.join(",");
    if (autoBatchKeyRef.current === key) return;
    autoBatchKeyRef.current = key;
    void runInfoBatch("auto");
  }, [driveLetters, drivesBusy, runInfoBatch]);

  const runSelfTest = useCallback(async () => {
    const target = driveDraft.trim();
    const targetKey = normalizeDriveKey(target);
    if (target === "") {
      setSelfTestErrorByDrive((map) => ({
        ...map,
        [targetKey]: tr("[INVALID_DRIVE] 请先选择/填写驱动器（如 F 或 F:）。"),
      }));
      return;
    }
    setSelfTestBusy(true);
    setSelfTestErrorByDrive((map) => omitInfoKey(map, targetKey));
    try {
      // 后端在调用前检查同盘租约：播放/抓取/探测/CD 任务进行中会返回 DRIVE_BUSY
      // （不 reject、不触碰设备）；SCSI 部分需要管理员，会按需 UAC 启动只读 helper。
      const dto = await driveSelfTest(target);
      if (!mountedRef.current) return;
      setSelfTestByDrive((map) => ({ ...map, [targetKey]: dto }));
      if (dto.error !== null) {
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("驱动器自检未完成"),
          message: tr("{0} · {1} · {2} · 耗时 {3}ms", dto.drive, dto.error.code, driveTestOutcome(dto.status).label, dto.elapsedMs),
        });
      } else if (dto.status === "GOOD") {
        toast.push({
          source: "user",
          kind: "success",
          title: tr("驱动器 SCSI 自检通过"),
          message: tr("{0} · SCSI GOOD · 耗时 {1}ms", dto.drive, dto.elapsedMs),
        });
      } else if (dto.status === "SELF_TEST_UNSUPPORTED") {
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("该光驱不支持 SCSI 自检"),
          message: tr("{0} · {1}（跨品牌/USB 桥不保证支持）", dto.drive, driveTestOutcome(dto.status).label),
        });
      } else {
        toast.push({
          source: "user",
          kind: "warn",
          title: tr("驱动器自检未通过"),
          message: tr("{0} · {1} · 耗时 {2}ms", dto.drive, driveTestOutcome(dto.status).label, dto.elapsedMs),
        });
      }
    } catch (selfTestFailure) {
      if (!mountedRef.current) return;
      const raw = toErrorMessage(selfTestFailure);
      setSelfTestErrorByDrive((map) => ({ ...map, [targetKey]: raw }));
      toast.pushError(tr("驱动器 SCSI 自检失败"), selfTestFailure, undefined, "user");
    } finally {
      if (mountedRef.current) setSelfTestBusy(false);
    }
  }, [driveDraft, toast]);

  const cancelRun = useCallback(async () => {
    setCancelBusy(true);
    try {
      const cancelled = await makemkvCliRunCancel(null);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消驱动器详情读取"),
        message: tr("任务号 {0}；已捕获的输出会保留。", cancelled),
      });
    } catch (cancelError) {
      toast.pushError(tr("取消驱动器详情读取失败"), cancelError, undefined, "user");
    } finally {
      if (mountedRef.current) setCancelBusy(false);
    }
  }, [toast]);

  const selectedEntry = result !== null ? listEntryFor(result, result.selectedDrive) : null;
  const info = result?.info ?? null;

  return (
    <section className="card" aria-label={tr("驱动器硬件信息")}>
      <div className="card-head">
        <h2 className="card-title">{tr("驱动器硬件信息")}</h2>
        <div className="card-head-actions">
          <span className="badge neutral">{tr("自动读取所有光驱")}</span>
          {onRefreshDrives !== undefined && (
            <button
              type="button"
              className="btn small ghost"
              onClick={() => void onRefreshDrives()}
              disabled={drivesBusy || batchRunning}
              title={tr("刷新光驱列表")}
            >
              {drivesBusy ? tr("刷新中…") : tr("刷新光驱列表")}
            </button>
          )}
        </div>
      </div>

      <p className="mkv-card-desc">
        {tr("读取所有可用光驱的 SCSI / MKB / UDF 与 LibreDrive 字段；SCSI 需要管理员权限， 同盘任务占用时自动跳过。")}
      </p>

      <div className="mkv-form-grid">
        <label className="cd-field" htmlFor="mkv-detail-drive">
          <span className="cd-field-label">{tr("驱动器（可手动填写）")}</span>
          <div className="mkv-inline-row">
            <input
              id="mkv-detail-drive"
              type="text"
              className="cd-input"
              placeholder={tr("例如 F / F:")}
              spellCheck={false}
              autoComplete="off"
              value={driveDraft}
              disabled={hardwareBusy}
              onChange={(event) => {
                changeDriveDraft(event.target.value);
              }}
            />
            {driveLetters.length > 0 && (
              <div className="mkv-drive-quick" role="group" aria-label={tr("驱动器快捷选择")}>
                {driveLetters.map((letter) => (
                  <button
                    key={letter}
                    type="button"
                    className={driveDisplay === `${letter}:` ? "btn small primary" : "btn small ghost"}
                    title={tr("切换到光驱 {0}:", letter)}
                    disabled={hardwareBusy}
                    onClick={() => {
                      changeDriveDraft(letter);
                    }}
                  >
                    {letter}:
                  </button>
                ))}
              </div>
            )}
          </div>
        </label>
      </div>

      <div className="actions mkv-run-actions">
        <button
          type="button"
          className="btn primary"
          onClick={() => void runInfoBatch("manual")}
          disabled={batchRunning || drivesBusy}
          title={tr("读取所有光驱的硬件信息")}
        >
          {batchRunning ? tr("读取中…") : tr("获取光驱信息")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void runSelfTest()}
          disabled={selfTestBusy || batchRunning || driveDisplay === ""}
          title={tr("执行 SCSI 自检（可能需要管理员权限）")}
        >
          {selfTestBusy ? tr("自检中…") : tr("驱动器自检（SCSI）")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void cancelRun()}
          disabled={!batchRunning || cancelBusy}
          title={tr("取消当前读取")}
        >
          {cancelBusy ? tr("取消中…") : tr("取消读取")}
        </button>
        {drives.length === 0 && (
          <span className="muted">{tr("光驱列表为空；可手动填写盘符。")}</span>
        )}
      </div>

      {batchRunning && (
        <div className="loading-line" role="status">
          {tr("{0}（SCSI 可能需要管理员权限）", batchLine ?? tr("正在读取所有可用光驱的硬件信息…"))}
        </div>
      )}

      {!batchRunning && batch !== null && batch.total > 0 && (
        <div className="muted" role="status" title={batchLine ?? undefined}>
          {batchLine}
        </div>
      )}

      {!batchRunning && batch !== null && batch.total === 0 && (
        <div className="muted" role="status">
          {tr("未检测到可用光驱。")}
        </div>
      )}

      {standardError !== null && (
        <ErrorNote
          title={tr("硬件信息读取失败")}
          message={standardError}
          hint={tr("可点「获取光驱信息」重试；SCSI 需要管理员权限。")}
          onDismiss={() =>
            driveKey !== ""
              ? setStandardErrorByDrive((map) => omitInfoKey(map, driveKey))
              : undefined
          }
        />
      )}

      {error !== null && (
        <ErrorNote
          title={tr("MakeMKV 驱动器详情读取失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={() =>
            driveKey !== "" ? setErrorByDrive((map) => omitInfoKey(map, driveKey)) : undefined
          }
        />
      )}

      {standard !== null && (
        <>
          <HardwareBar drive={standard.drive} dto={standard} info={info} listEntry={selectedEntry} />
          {standard.scsi === null && standard.scsiError !== null && (
            <div className="hw-info-hint" role="note">
              {tr("SCSI 未读取（{0}）。仍会显示 MKB 与 UDF 信息。", standard.scsiError.code)}
            </div>
          )}
        </>
      )}

      {result !== null && (result.timedOut || result.cancelled) && (
        <div className="mkv-terminal-note" role="note">
          {result.timedOut
            ? tr("f --info 已超时终止，以下为终止前捕获的部分输出。")
            : tr("f --info 已取消，以下为取消前捕获的部分输出。")}
        </div>
      )}

      {result !== null && (
        <>
          <div className="mkv-drive-summary" role="status">
            <span className="badge neutral">{tr("MakeMKV f -l 列出 {0} 台光驱", result.drives.length)}</span>
            <span className={`badge ${result.timedOut || result.cancelled ? "warn" : "ok"}`}>
              {result.infoOutcome === "notRequested"
                ? tr("未执行 --info")
                : makemkvRawOutcomeLabel(result.infoOutcome)}
            </span>
            <span className="muted">
              {tr("{0} · 耗时 {1} · f -l {2}{3} · 退出码 {4}",
                makemkvRawKindLabel("driveDetails"),
                formatElapsedMs(result.elapsedMs),
                formatElapsedMs(result.listElapsedMs),
                result.infoElapsedMs !== null ? ` · --info ${formatElapsedMs(result.infoElapsedMs)}` : "",
                result.infoExitCode === null ? tr("未知") : result.infoExitCode,
              )}
            </span>
          </div>

          {selectedEntry !== null && (
            <div className="mkv-drive-meta">
              {tr("设备（f -l）：")}<span className="mono">{selectedEntry.devicePath}</span>
              {" · "}{tr("厂商/型号/固件：")}
              <span className="mono">{makemkvDriveListEntryLabel(selectedEntry)}</span>
              {selectedEntry.serial !== null && (
                <>
                  {" · "}{tr("序列号：")}<span className="mono">{selectedEntry.serial}</span>
                </>
              )}
            </div>
          )}

          <details className="mkv-stream">
            <summary>{tr("--info 原始输出（{0} 字符）", result.rawText.length)}</summary>
            <div className="mkv-stream-actions">
              <MakemkvCopyButton text={result.rawText} label={tr("MakeMKV f --info 原始 stdout")} />
            </div>
            <pre className="mkv-command-line">{result.rawText === "" ? tr("（无输出）") : result.rawText}</pre>
          </details>

          {result.rawStderr !== "" && (
            <details className="mkv-stream">
              <summary>{tr("原始 --info stderr")}</summary>
              <div className="mkv-stream-actions">
                <MakemkvCopyButton text={result.rawStderr} label={tr("MakeMKV f --info 原始 stderr")} />
              </div>
              <pre className="mkv-command-line">{result.rawStderr}</pre>
            </details>
          )}

          <details className="mkv-stream">
            <summary>{tr("f -l 原始输出（{0} 字符）", result.listRawText.length)}</summary>
            <div className="mkv-stream-actions">
              <MakemkvCopyButton text={result.listRawText} label={tr("MakeMKV f -l 原始 stdout")} />
            </div>
            <pre className="mkv-command-line">
              {result.listRawText === "" ? tr("（无输出）") : result.listRawText}
            </pre>
          </details>

          {info !== null && info.fields.length > 0 && (
            <details className="mkv-unknown-lines">
              <summary>{tr("全部 SDF 字段（{0}）", info.fields.length)}</summary>
              <ul className="notes">
                {info.fields.map((field) => (
                  <li key={`${field.section}-${field.code}-${field.name}`}>
                    <span className="mono">
                      {makemkvSdfSectionLabel(field.section)} · {field.code}:{field.name}
                    </span>{" "}
                    = <span className="mono">{field.value}</span>
                  </li>
                ))}
              </ul>
            </details>
          )}

          {result.truncated && (
            <div className="muted" role="note">
              {tr("输出过大，已截断（超过 4 MiB）；字段解析基于截断前内容。")}
            </div>
          )}
          {result.killUnconfirmed && (
            <div className="mkv-terminal-note" role="note">
              {tr("已请求终止进程但尚未确认退出，请勿重复启动同一任务。")}
            </div>
          )}
        </>
      )}

      {standard !== null && standard.scsi !== null && (
        <details className="mkv-stream">
          <summary>{tr("SCSI 原始响应")}</summary>
          <pre className="mkv-command-line">{[
            `INQUIRY: ${standard.scsi.raw.inquiryHex}`,
            `GET CONFIG: ${standard.scsi.raw.getConfigurationHex}`,
            `READ CAPACITY: ${standard.scsi.raw.readCapacityHex}`,
            `READ DISC STRUCTURE 0x00: ${standard.scsi.raw.discInformationHex}`,
            `AACS feature 0x010D: ${standard.scsi.raw.aacsFeatureHex}`,
          ].join("\n")}</pre>
        </details>
      )}

      {selfTestBusy && (
        <div className="loading-line" role="status">
          {tr("正在执行 SCSI 自检（最长 120 秒，可能需要管理员权限）…请勿同时对同一光驱播放或抓取。")}
        </div>
      )}

      {selfTestError !== null && (
        <ErrorNote
          title={tr("驱动器 SCSI 自检失败")}
          message={selfTestError}
          hint={tr("自检需要管理员权限；同盘任务占用会被拒绝。")}
          onDismiss={() =>
            driveKey !== ""
              ? setSelfTestErrorByDrive((map) => omitInfoKey(map, driveKey))
              : undefined
          }
        />
      )}

      {selfTest !== null && <SelfTestFields dto={selfTest} />}

      <p className="mkv-card-note">
        {tr("SCSI 自检会占用光驱，请勿在播放或抓取时执行；同盘任务进行中会被拒绝。")}
      </p>
    </section>
  );
}
