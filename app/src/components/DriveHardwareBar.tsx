import { tr } from "../i18n/text.ts";
import { driveIdentity, libreStatus } from "../lib/driveHardware";
import { detectedPlayStation, hasMedia } from "../lib/opticalMedia";
import {
  DETECTION_LABELS,
  DISC_KIND_LABELS,
  formatBytes,
  formatDriveBadge,
  formatHex,
} from "../lib/format";
import { makemkvBoolLabel } from "../lib/makemkv-cli";
import type {
  DiscInfoDto,
  DriveStandardInfoDto,
  MakemkvDriveDetailsDto,
  DriveSummary,
  ScsiDriveDto,
} from "../lib/types";

/** `null`/空串统一显示 `未知`（不猜测、不隐藏）。 */
function cellText(value: string | number | null | undefined): string | null {
  return value == null ? null : String(value).trim() || null;
}

function hexCell(value: number | null | undefined): string | null {
  return value == null ? null : formatHex(value, 2);
}

/** 设备详情中的一项。 */
interface HardwareCell {
  label: string;
  value: string | null;
  mono?: boolean;
  /** 读取标准规格前，保留相应的字段位置。 */
  pending?: boolean;
}

export interface DriveHardwareBarProps {
  /** 当前选中的盘符字母（如 `G`）。 */
  drive: string;
  summary?: DriveSummary;
  /** 来源页内联诊断，批量诊断页有自己的原始输出。 */
  showDiagnostics?: boolean;
  /** 盘片识别结果（缓存/探测/插盘事件，可能为 null）。 */
  disc: DiscInfoDto | null;
  /** `scsi_probe_drive` 结果（Pioneer 身份/PureRead/速度档，可能为 null）。 */
  scsi: ScsiDriveDto | null;
  /** MakeMKV `f --info` SDF/LibreDrive 结果（可能为 null）。 */
  libre: MakemkvDriveDetailsDto | null;
  /** `drive_standard_info` 的 SCSI/MKB/UDF 只读规格（可能为 null）。 */
  standard: DriveStandardInfoDto | null;
}

/**
 * 直接显示当前设备的已知字段，标准规格单独按需读取。原始命令输出仍可展开核对。
 */
export function DriveHardwareBar({
  drive,
  summary,
  showDiagnostics = false,
  disc,
  scsi,
  libre,
  standard,
}: DriveHardwareBarProps) {
  const stdScsi = standard?.scsi ?? null;
  const mkb = standard?.mkb ?? null;
  const udf = standard?.udf ?? null;

  const { model, firmware, pioneer, entry } = driveIdentity(
    summary ?? { drive, ready: false, label: null }, libre, scsi, standard,
  );

  const info = entry ? libre?.info : null;
  const ability = (value?: boolean | null) => value == null ? null : value ? tr("支持") : tr("不支持");
  const deviceFields: HardwareCell[] = [
    { label: tr("光驱"), value: formatDriveBadge(drive), mono: true },
    { label: tr("机型"), value: model || null },
    { label: tr("序列号"), value: cellText(scsi?.serial ?? entry?.serial ?? stdScsi?.serial), mono: true },
    { label: tr("固件版本"), value: firmware || null, mono: true },
    { label: tr("固件日期"), value: cellText(stdScsi?.firmwareDate), mono: true, pending: !standard },
    { label: tr("最高 AACS 版本"), value: cellText(standard?.highestAacs?.value), mono: true, pending: !standard },
    { label: tr("驱动器总线加密"), value: hexCell(stdScsi?.aacs?.busEncryptionFlags), mono: true, pending: !standard },
    { label: tr("设备路径"), value: cellText(scsi?.devicePath ?? entry?.devicePath ?? stdScsi?.devicePath), mono: true },
    { label: tr("设备标识"), value: cellText(entry?.rawId), mono: true },
  ];
  const libreFields: HardwareCell[] = [
    { label: tr("LibreDrive 状态"), value: libreStatus(info?.status).label },
    { label: tr("驱动器平台"), value: cellText(info?.drivePlatform), mono: true },
    { label: tr("固件名称"), value: cellText(info?.firmwareName), mono: true },
    { label: tr("固件类型"), value: cellText(info?.firmwareType) },
    { label: tr("DVD 全区"), value: ability(info?.dvdAllRegions) },
    { label: tr("BD 原始数据读取"), value: ability(info?.bdRawDataRead) },
    { label: tr("BD 原始元数据读取"), value: ability(info?.bdRawMetadataRead) },
    { label: tr("不限速读取"), value: ability(info?.unrestrictedReadSpeed) },
    { label: tr("SDF.bin 版本"), value: cellText(info?.sdfBinVersion), mono: true },
    { label: tr("SDF 模板状态"), value: libreStatus(info?.templateStatus).label },
    { label: tr("SDF 识别串"), value: cellText(info?.autodetectString), mono: true },
  ];
  if (info?.firmwareVersion && info.firmwareVersion !== firmware) {
    libreFields.push({ label: tr("SDF 固件版本"), value: info.firmwareVersion, mono: true });
  }
  if (pioneer && scsi) {
    const pureRead = scsi.pureRead ? `${scsi.pureRead.modeName} (${scsi.pureRead.enabled ? "ON" : "OFF"})` : null;
    deviceFields.push({ label: tr("PureRead / 速度档"), value: [pureRead, cellText(scsi.quietProfile?.name)].filter(Boolean).join(" · ") || null });
  }
  if (standard) {
    // 保留毫秒精度，窄列可在日期与时间之间自然换行。
    const queriedAt = cellText(standard.queriedAt)?.replace(/^(\d{4}-\d{2}-\d{2})T([\d:.]+)Z$/, "$1 $2");
    deviceFields.push({ label: tr("查询时间（UTC）"), value: queriedAt ?? null, mono: true });
    if (stdScsi?.aacs) deviceFields.push({ label: tr("总线加密能力"), value: ability(stdScsi.aacs.busEncryptionCapable) });
  }
  const discFields: HardwareCell[] = [];
  const showDisc = disc !== null || (summary && hasMedia(summary)) ||
    (summary?.mediaPresent !== false && standard !== null);
  if (showDisc) {
    const platform = detectedPlayStation(disc);
    const label = disc?.label?.trim() || summary?.label?.trim();
    const udfLabel = udf?.volumeLabel?.trim();
    const rawSize = stdScsi?.guiSizeLabel?.trim() ||
      (stdScsi?.capacityBytes != null ? formatBytes(stdScsi.capacityBytes) : null);
    const discType = [stdScsi?.discType, stdScsi?.layerCount != null && `${stdScsi.layerCount}L`]
      .filter(Boolean).join(" · ");
    // 普通识别优先读文件系统，不能把这个值当成 SCSI 原始容量或 UDF 卷空间。
    discFields.push(
      { label: tr("盘片"), value: platform?.toUpperCase() ?? (disc ? DISC_KIND_LABELS[disc.kind] : null) },
      {
        label: udfLabel && (!label || udfLabel === label) ? tr("卷标（UDF）") : tr("卷标"),
        value: label || udfLabel || (disc ? tr("无卷标") : null),
      },
      { label: tr("识别来源"), value: disc ? cellText(DETECTION_LABELS[disc.detection] ?? disc.detection) : null },
    );
    if (label && udfLabel && udfLabel !== label) {
      discFields.push({ label: tr("卷标（UDF）"), value: udfLabel });
    }
    if (disc?.sizeBytes != null) {
      discFields.push({ label: tr("识别容量"), value: formatBytes(disc.sizeBytes) });
    }
    const specs: HardwareCell[] = [
      { label: tr("原始容量"), value: cellText(rawSize) },
      { label: tr("盘类型 / 层数"), value: cellText(discType) },
      { label: tr("当前规格"), value: cellText(stdScsi?.currentProfileName ?? stdScsi?.currentProfile) },
      { label: tr("光盘时间戳"), value: cellText(udf?.recordingTimestamp), mono: true },
      { label: tr("UDF 可见卷空间"), value: udf?.volumeTotalBytes != null ? formatBytes(udf.volumeTotalBytes) : null },
      { label: tr("MKB / AACS 版本"), value: mkb ? `${mkb.version} / ${cellText(mkb.aacsProtectionVersion) ?? tr("未知")}` : null },
      { label: tr("保护串"), value: cellText(mkb?.protection), mono: true },
      { label: tr("光盘总线加密"), value: hexCell(mkb?.contentCert?.busEncryptionFlags), mono: true },
      { label: tr("内容类别"), value: cellText(mkb?.contentCert?.categoryLabel) },
    ];
    discFields.push(...specs.map(cell => ({ ...cell, pending: !standard })));
  }

  const group = (title: string, fields: HardwareCell[]) => (
    <section className="hw-section">
      <h3>{title}</h3>
      <dl className="hw-info-bar" aria-label={formatDriveBadge(drive) + " " + title}>
        {fields.map((cell, index) => (
          <div className="hw-info-cell" key={index}>
            <dt>{cell.label}</dt>
            <dd className={cell.mono && !cell.pending && cell.value !== null ? "mono" : undefined}
              data-unknown={cell.pending || cell.value === null || undefined}>
              {cell.pending ? <>
                <span title={tr("尚未读取完整规格")} aria-hidden="true">—</span>
                <span className="visually-hidden">{tr("未读取")}</span>
              </> : cell.value ?? tr("未知")}
            </dd>
          </div>
        ))}
      </dl>
    </section>
  );

  return (
    <>
      <div className="hw-sections">
        {group(tr("光驱信息"), deviceFields)}
        {group("LibreDrive", libreFields)}
        {discFields.length > 0 && group(tr("光盘信息"), discFields)}
      </div>
      {showDiagnostics && (entry || standard) && (
        <details className="bs-flat-details hw-diagnostics">
          <summary>{tr("原始输出与诊断")}</summary>
          {entry && libre && <>
            {libre.rawText && <pre className="bs-raw-pre">{libre.rawText}</pre>}
            {libre.rawStderr && <pre className="bs-raw-pre">{libre.rawStderr}</pre>}
            {info && <pre className="bs-raw-pre">{JSON.stringify(info, null, 2)}</pre>}
            {!!libre.unavailable?.length && <ul className="bs-compact-list">
              {libre.unavailable.map((item) => <li key={item.id}><span>{item.label}</span> {item.reason}</li>)}
            </ul>}
          </>}
          {standard && <pre className="bs-raw-pre">{JSON.stringify(standard, null, 2)}</pre>}
        </details>
      )}
    </>
  );
}

/** 判断是否有任何硬件数据可展示（否则显示自动读取占位）。 */
export function hasDriveHardwareData(
  disc: DiscInfoDto | null,
  scsi: ScsiDriveDto | null,
  libre: MakemkvDriveDetailsDto | null,
  standard: DriveStandardInfoDto | null,
): boolean {
  return disc !== null || scsi !== null || libre !== null || standard !== null;
}

/** LibreDrive SDF 布尔能力的紧凑标签（用于诊断区，不影响主条）。 */
export function driveSdfAbilityLabel(libre: MakemkvDriveDetailsDto | null): string {
  const info = libre?.info ?? null;
  if (info === null) return tr("未知");
  return [
    `DVD all regions ${makemkvBoolLabel(info.dvdAllRegions)}`,
    `BD raw data ${makemkvBoolLabel(info.bdRawDataRead)}`,
    `BD raw metadata ${makemkvBoolLabel(info.bdRawMetadataRead)}`,
    tr("不限速 {0}", makemkvBoolLabel(info.unrestrictedReadSpeed)),
  ].join(" · ");
}
