import { labels, tr } from "../i18n/text.ts";
import { normalizeDriveId } from "./format.ts";
import type {
  DriveSelfTestStatus, DriveStandardInfoDto, DriveSummary, MakemkvDriveDetailsDto, ScsiDriveDto,
} from "./types";

const SELF_TEST_LABELS: Record<DriveSelfTestStatus, string> = labels({
  GOOD: "自检通过",
  SELF_TEST_UNSUPPORTED: "设备不支持自检",
  SELF_TEST_FAILED: "光驱报告自检失败",
  SELF_TEST_BUSY: "设备忙，请稍后重试",
  SELF_TEST_TIMEOUT: "自检超时，请重试",
  SELF_TEST_NOT_READY: "光驱未就绪",
  SELF_TEST_UNIT_ATTENTION: "设备状态有变化，请重试",
  NOT_OPTICAL_DRIVE: "未识别为光驱",
  CANCELLED: "自检已取消",
  ERROR: "自检未完成",
});

export function driveTestOutcome(status: DriveSelfTestStatus) {
  const label = SELF_TEST_LABELS[status] ?? status;
  const tone = status === "GOOD" ? "ok"
    : status === "SELF_TEST_FAILED" ? "error"
    : status === "SELF_TEST_UNSUPPORTED" || status === "NOT_OPTICAL_DRIVE" || status === "CANCELLED"
      ? "neutral" : "warn";
  return { label, tone };
}

export function deviceKey({ drive, identity }: DriveSummary): string {
  return JSON.stringify([drive, identity?.vendor, identity?.product, identity?.revision]);
}

/** f -l 是全机列表。只认本次 --info 的目标和它在列表中的唯一条目。 */
export function selectedDevice(drive: string, result?: MakemkvDriveDetailsDto | null) {
  if (!result || normalizeDriveId(result.selectedDrive) !== drive) return null;
  const entries = result.drives.filter((entry) =>
    normalizeDriveId(entry.driveLetter ?? entry.devicePath) === drive);
  return entries.length === 1 ? entries[0] : null;
}

/** 卷标、型号子串、其他盘和 SDF 模板都不能证明厂商。冲突时禁用厂商操作。 */
export function driveIdentity(
  summary: DriveSummary,
  libre?: MakemkvDriveDetailsDto | null,
  scsi?: ScsiDriveDto | null,
  standard?: DriveStandardInfoDto | null,
) {
  const { drive, identity } = summary;
  const entry = selectedDevice(drive, libre);
  const inquiry = scsi?.drive === drive && scsi.inquiry.isOptical ? scsi.inquiry : null;
  const device = standard?.drive === drive && standard.scsi?.inquiry.isOptical ? standard.scsi : null;
  const vendors = [identity?.vendor, inquiry?.vendor, device?.inquiry.vendor, entry?.vendor]
    .map((value) => value?.trim()).filter(Boolean);
  const product = identity?.product?.trim() || inquiry?.model || device?.inquiry.product || entry?.product;
  return {
    pioneer: vendors.length > 0 && vendors.every((vendor) => vendor?.toUpperCase() === "PIONEER"),
    model: [vendors[0], product].filter(Boolean).join(" ").replace(/\s+/g, " "),
    firmware: identity?.revision?.trim() || inquiry?.revision || device?.firmwareVersion ||
      entry?.firmware || (entry && libre?.info?.firmwareVersion),
    entry,
  };
}

/** 只显示 Identification 的实际状态。未启用、未知、不支持是不同结论。 */
export function libreStatus(raw?: string | null): {
  state: "enabled" | "possible" | "disabled" | "unsupported" | "unknown" | "other";
  label: string | null;
} {
  const status = raw?.trim();
  if (!status || /^(unknown|n\/a)$/i.test(status)) return { state: "unknown", label: null };
  if (/not yet enabled/i.test(status)) return { state: "possible", label: tr("可能支持，尚未启用") };
  if (/not supported|unsupported|not possible|^no$/i.test(status)) return { state: "unsupported", label: tr("不支持") };
  if (/not enabled|disabled/i.test(status)) return { state: "disabled", label: tr("未启用") };
  if (/^(enabled|loaded|yes)$/i.test(status)) return { state: "enabled", label: tr("已启用") };
  return { state: "other", label: status };
}
