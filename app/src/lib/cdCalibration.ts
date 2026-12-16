import { tr } from "../i18n/text.ts";
import { parseManualOffset } from "./cd.ts";
import type { CdCalibrationRecordDto, CdCalibrationStatusDto } from "./types";

/**
 * 校准任务归属：同页「推荐卡」（自动校准）与「高级偏移校准向导」共用同一条
 * `cdcal://event` 通道，事件本身没有 kind/drive 字段，只能用启动时拿到的 jobId
 * 记录归属，两个入口再各自按归属过滤，避免向导的进度/结果串到推荐卡（反之亦然）。
 */
export type CdCalibrationJobOwner = "auto" | "wizard";

/** jobId → 启动入口。仅内存态：页面刷新后未知任务由推荐卡兜底接管（见 refreshResult）。 */
const calibrationJobOwners = new Map<string, CdCalibrationJobOwner>();
const MAX_TRACKED_CALIBRATION_JOBS = 24;

/** 记录「哪个入口启动了这个校准任务」。 */
export function rememberCdCalibrationJobOwner(
  jobId: string,
  owner: CdCalibrationJobOwner,
): void {
  if (jobId.trim() === "") return;
  calibrationJobOwners.set(jobId, owner);
  while (calibrationJobOwners.size > MAX_TRACKED_CALIBRATION_JOBS) {
    const oldest = calibrationJobOwners.keys().next().value;
    if (oldest === undefined) break;
    calibrationJobOwners.delete(oldest);
  }
}

/** 查询校准任务归属；未知（例如页面刚刷新）返回 null。 */
export function cdCalibrationJobOwner(jobId: string): CdCalibrationJobOwner | null {
  return calibrationJobOwners.get(jobId) ?? null;
}

interface OffsetNotice {
  title: string;
  help: string;
  state: "unchecked" | "ready" | "recommended" | "manual";
}

function signed(value: number) {
  return (value > 0 ? "+" : "") + value;
}

export function cdCalibrationRecordLabel(record: CdCalibrationRecordDto): string {
  const method = record.origin === "accurate_rip_calibration" ? "AccurateRip"
    : record.origin === "eac_reference_disc_calibration" ? "EAC"
    : record.origin === "manual_confirmation" ? tr("手动确认") : record.origin;
  const confidence = record.tentative ? tr("暂定未验证") : record.verified ? tr("已验证") : tr("未验证");
  return [method, tr("读偏移 {0}{1}", record.offset > 0 ? "+" : "", record.offset), confidence, record.referenceDisc]
    .filter(Boolean).join(" · ");
}

/** 与抓轨解析一致。建议值不能当成会采用的偏移，手动输入只影响本次抓轨。 */
export function cdOffsetNotice(
  status: CdCalibrationStatusDto | null,
  manual: string | null,
): OffsetNotice {
  if (manual !== null) {
    const offset = parseManualOffset(manual);
    return {
      title: offset === null ? tr("手动偏移无效") : tr("手动偏移 ") + signed(offset),
      help: offset === null ? tr("请在更多选项中修正，或改用自动偏移。") : tr("仅用于本次抓轨，已保存的校准不变。"),
      state: "manual",
    };
  }
  if (status === null) {
    return { title: tr("光驱校准"), help: tr("读取曲目时会检查读偏移，帮助对齐每首歌的起止点。"), state: "unchecked" };
  }
  const value = status.effective;
  if (value?.adopted && value.verified) {
    return {
      title: value.source === "drive_offsets_table" ? tr("已匹配官方偏移") : tr("光驱已校准"),
      help: tr("读偏移 {0} 个采样，可直接抓轨。", signed(value.offset)),
      state: "ready",
    };
  }
  if (value?.adopted) {
    return {
      title: tr("偏移未验证"),
      help: tr("将使用已确认的 {0} 个采样。自动校准可能联网读盘。", signed(value.offset)),
      state: "recommended",
    };
  }
  if (status.warning && !value) {
    return { title: tr("无法确认校准状态"), help: tr("请查看校准详情。自动校准可能联网读盘。"), state: "recommended" };
  }
  return {
    title: tr("建议先校准"),
    help: value?.needsConfirmation
      ? tr("候选偏移尚未验证，不会自动采用。校准可能联网读盘。")
      : tr("校准可对齐音轨起止点，可能联网读盘。跳过将使用 0 偏移。"),
    state: "recommended",
  };
}
