/**
 * CD 抓轨前端纯逻辑（R55）：阶段/状态文案、错误码提示、格式化。
 *
 * 约束：
 * - **不伪造数据**：本文件只做 label/格式化，所有 TOC/CRC/AR/CTDB 值都来自后端；
 * - 不发起 IPC（便于单测式推理）；命令封装在 `lib/ipc.ts`。
 */

import { labels, tr } from "../i18n/text.ts";
import { parseErrorCode } from "./format.ts";
import type {
  CdArResultDto,
  CdCalibrationStatusDto,
  CdCalibrationSuggestionDto,
  CdCtdbRepairResultDto,
  CdCtdbResultDto,
  CdHtoaDto,
  CdMetadataCandidateDto,
  CdMetadataDto,
  CdMetadataSourceDto,
  CdMetadataTrackDto,
  CdOffsetCandidateDto,
  CdOffsetSuggestionDto,
  CdOutcomeBadge,
  CdPhase,
  CdRipResultDto,
  CdTocDto,
  CdToolStatusDto,
  CdTrackDto,
  CdTrackResultDto,
} from "./types";

/* ─── 阶段 ─────────────────────────────────────────────────────────────── */

export const CD_PHASE_LABELS: Record<CdPhase, string> = labels({
  probing: "读取曲目",
  reading: "抓取音轨",
  htoa: "检查隐藏轨",
  encoding: "FLAC 编码",
  verifying: "校验音频",
  writing: "保存文件",
  done: "完成",
  error: "失败",
  cancelled: "已取消",
});

/** 流水线阶段顺序（进度条分段/阶段列表高亮用；终态不在其中）。 */
export const CD_PIPELINE_PHASES: ReadonlyArray<CdPhase> = [
  "probing",
  "reading",
  "htoa",
  "encoding",
  "verifying",
  "writing",
];

export function isCdTerminalPhase(phase: CdPhase): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

export function cdPhaseLabel(phase: CdPhase): string {
  return CD_PHASE_LABELS[phase] ?? phase;
}

/** 阶段是否已经过（用于流水线步骤着色；`current` 为当前阶段）。 */
export function cdPhaseReached(current: CdPhase, phase: CdPhase): boolean {
  const currentIndex = CD_PIPELINE_PHASES.indexOf(current);
  const index = CD_PIPELINE_PHASES.indexOf(phase);
  if (current === "done") return true;
  if (currentIndex < 0 || index < 0) return false;
  return index <= currentIndex;
}

/* ─── 错误码提示（后端 reject `[CODE] 中文说明`）──────────────────────────── */

const CD_ERROR_HINTS: Record<string, string> = labels({
  CD_INVALID_DRIVE:
    "盘符无效，请在下拉框中选择光驱。",
  CD_NO_DISC: "光驱中没有光盘，请插入音乐 CD 后重试。",
  CD_DEVICE_NOT_READY: "光驱未就绪，请稍后重试。",
  CD_ACCESS_DENIED:
    "打开光驱被拒绝，请关闭占用光驱的程序（如播放器或 MakeMKV）后重试。",
  CD_DEVICE_BUSY: "光驱正被其他程序占用，请关闭后再试。",
  CD_IOCTL_UNSUPPORTED:
    "该设备不支持读取 CD-ROM 曲目表（常见于虚拟光驱或特殊转接芯片）。",
  CD_UDF_NOT_MOUNTED:
    "Windows 未挂载该盘文件系统，但不影响曲目表读取；若持续失败请重插光盘。",
  CD_DATA_DISC:
    "这是数据光盘或影碟，不是音乐 CD；CD 抓轨仅支持音乐 CD。",
  // R78：空白可写介质（如空白 CD-RW）与 DVD/蓝光/UHD 视频盘分开报，均给可行动作。
  CD_NO_AUDIO_TRACKS:
    "该光盘没有音轨（空白可写盘），请换入音乐 CD。",
  CD_VIDEO_DISC:
    "请在左侧选择「影碟」播放或保存视频。这里仅支持音乐 CD。",
  CD_NOT_AUDIO: "该光盘没有音频轨（不是 Audio CD），无法抓轨。",
  CD_MALFORMED_RESPONSE:
    "光驱返回的曲目表结构无效（可能是设备兼容性问题），请将错误信息反馈给开发者。",
  CD_TOOL_MISSING:
    "缺少 CD 抓轨组件，请前往「运行环境」安装 cyanrip 和 flac。",
  CD_RIP_BUSY: "已有抓轨任务在运行，请等待完成或先取消。",
  CD_DRIVE_BUSY: "该光驱正被另一个抓轨任务占用。",
  // R56：设备租约统一错误码（与播放/探测共用同一张每盘租约表，取代旧的 CD_DRIVE_BUSY 手写锁）。
  DRIVE_BUSY:
    "光驱正被其他操作占用，请先停止播放或取消当前任务后重试（其他光驱可并行使用）。",
  DRIVE_INVALID: "盘符无效，请重新选择光驱（仅支持 A–Z）。",
  NO_ELIGIBLE_DRIVE:
    "未检测到可用光驱或光驱中无光盘，请放入光盘后重试。",
  CD_NO_ACTIVE_JOB: "当前没有正在进行的抓轨任务。",
  CD_JOB_NOT_FOUND: "未找到对应的抓轨任务，请刷新状态。",
  CD_CANCELLED: "抓轨已取消，临时文件已清理。",
  CD_OUTPUT_DIR_INVALID:
    "输出目录无效，请填写存在的完整路径（如 D:\\Music\\CD）并确保可写。",
  CD_OUTPUT_EXISTS:
    "输出目录下同名专辑目录已存在（重试 99 次仍冲突），请更换输出目录或清理旧文件。",
  CD_INVALID_OPTIONS:
    "抓轨参数无效：请至少勾选「整轨」或「分轨」，FLAC 级别 0–8、paranoid 级别 0–3、验证轮次 (-r) 5–50、重复校验 (-Z) 2–5、自动重抓 0–2。",
  CD_INVALID_METADATA: "元数据无效：轨道号须为 1–99 且不能重复。",
  CD_TOC_INVALID: "曲目表数据无效或已过期，请重新读取曲目。",
  CD_READ_ERRORS:
    "多次重读后仍有无法修复的读取错误，可能是盘面损伤；请清洁光盘后重试，详情已附在消息中。",
  CD_READ_FAILED:
    "读盘出现不可恢复错误：请清洁光盘/降低速度后重试；若持续出现可能是盘面损伤。",
  CD_BACKEND_UNSUPPORTED: "当前抓轨组件不支持该操作，请更新 cyanrip 后重试。",
  // R89：CD 元数据源设置 / 实验性平台源风险确认。
  CD_METADATA_SETTINGS_INVALID:
    "CD 元数据设置无效：iTunes 地区须为两位国家码（如 us / jp / gb），Discogs 令牌只能包含不含空格的可见 ASCII 字符。",
  CD_METADATA_RISK_CONFIRM_REQUIRED:
    "在「元数据源与自动查询」中确认启用平台 URL 源并保存，再点击「联网查询」。",
  // R92：实验性平台 URL 源未启用。
  CD_PLATFORM_SOURCES_DISABLED:
    "请先在「元数据源与自动查询」中启用平台 URL 源并保存。",
  CD_PCM_INCOMPLETE: "读盘结果不完整：请重试；若持续出现请反馈 cyanrip 版本与日志。",
  CD_ENCODER_MISSING: "缺少 flac.exe，请前往「运行环境」安装 flac 编码器。",
  CD_ENCODER_SPAWN_FAILED: "无法启动 flac，请检查组件目录路径和执行权限。",
  CD_ENCODER_INVALID_CONFIG: "FLAC 编码参数无效（压缩级别需为 0–8），请调整设置。",
  CD_ENCODE_INVALID_PCM: "音频编码输入异常，请重试并反馈日志。",
  CD_ENCODE_PCM_MISMATCH:
    "读取的音频帧数与曲目表不一致，请重新读取曲目后重试。",
  CD_ENCODE_INVALID_CUESHEET: "CUE 校验失败（flac 拒绝），请反馈日志排查。",
  CD_ENCODE_INVALID_TAGS: "FLAC 标签无效，请检查曲名或艺术家名称中是否含有控制字符。",
  CD_ENCODE_INVALID_PICTURE: "无法识别封面图片（仅支持 JPEG / PNG），请更换封面。",
  CD_ENCODE_VERIFY_FAILED: "FLAC 校验失败，可能是磁盘或内存异常，已删除该文件。",
  CD_ENCODE_DISK_FULL: "磁盘空间不足，请清理输出目录所在磁盘后重试。",
  CD_ENCODE_FAILED: "FLAC 编码失败，请查看下方日志并重试。",
  CD_ENCODE_IO_ERROR: "编码过程发生磁盘读写错误，请检查输出目录权限和剩余空间。",
  CD_IO_ERROR: "磁盘读写错误，请检查输出目录写入权限和剩余空间。",
  CD_CUE_FAILED: "CUE 生成失败，请重新读取曲目后重试。",
  CD_LOG_WRITE_FAILED: "抓轨日志写入失败，请检查输出目录是否可写。",
  CD_INTERNAL_ERROR: "抓轨出现内部错误，请重试；若持续出现，请复制错误信息反馈。",
  // R94：读偏移校准（实验性）错误码
  CD_CAL_BUSY: "已有校准任务在运行，请等待完成或先取消。",
  CD_CAL_NO_ACTIVE_JOB: "当前没有正在进行的校准任务。",
  CD_CAL_JOB_NOT_FOUND: "未找到对应的校准任务，请刷新状态。",
  CD_CAL_INVALID_DRIVE: "盘符非法：请重新选择光驱。",
  CD_CAL_INVALID_OPTIONS:
    "校准参数无效：搜索半径 1–2939 采样对、轨数 1–2、总时限 5–60 秒。",
  CD_CAL_TOOL_MISSING:
    "缺少校准组件，请前往「运行环境」安装 cyanrip 和 flac。",
  CD_CAL_NOT_AUDIO: "该光盘没有音频轨（不是 Audio CD），无法校准。",
  CD_CAL_CONFIRM_REQUIRED:
    "写入设置需要明确确认，请勾选确认后再点击「应用」。",
  CD_CAL_NO_RESULT:
    "没有可应用的校准结果，请先完成一次唯一命中的校准。",
  CD_CAL_RESULT_DRIVE_MISMATCH:
    "请重新读取当前光驱，再选择候选偏移或重新校准。",
  CD_CAL_RESULT_NOT_FOUND:
    "该偏移不在最近一次校准结果中，请重新校准。",
  CD_CAL_RESULT_METHOD_MISMATCH:
    "最近一次校准方式与当前来源不一致，请用对应方式重新校准后再应用。",
  CD_CAL_INVALID_ORIGIN:
    "未知校准来源，仅支持 AccurateRip 校准、EAC 参考盘校准或手动确认。",
  CD_CAL_STORE_FAILED:
    "校准设置读写失败，请检查 %LOCALAPPDATA%\\Blushift 权限；损坏文件不会被自动覆盖。",
  CD_CAL_READ_FAILED:
    "以偏移 0 读取参考盘失败，请清洁光盘或降速后重试；若持续失败可能是盘面损伤。",
  CD_CAL_INVALID_TOC: "无法计算 AccurateRip DiscID，请重新读取曲目。",
  CD_CAL_DB_MISMATCH:
    "AccurateRip 记录的轨道数与当前曲目表不一致，请重新读取或更换光盘。",
  CD_CAL_CANCELLED: "校准已取消（未写入任何设置）。",
  // R113：EAC 离线参考盘校准（EAC_REF_*）
  EAC_REF_TABLE_INVALID:
    "EAC 参考盘数据表不可用（内置表损坏或 BLUSHIFT_EAC_REFERENCE_DISCS 指向的文件无效），请检查文件或改用 AccurateRip 校准。",
  EAC_REF_TABLE_EMPTY: "EAC 参考盘数据表为空，该功能已禁用。",
  EAC_REF_INVALID_ZERO_PAIR:
    "EAC 参考盘零点配置无效，请检查 BLUSHIFT_EAC_REFERENCE_ZERO_PAIR（默认 11079）。",
  EAC_REF_INVALID_TOC: "无法计算 CDDB DiscID，请重新读取曲目。",
  EAC_REF_NO_AUDIO_TRACKS: "该光盘没有音频轨，无法用 EAC 参考盘校准。",
  EAC_REF_WINDOW_OUT_OF_RANGE:
    "参考段（LBA 111091 起 40 扇区）不在该盘连续音频区内，无法用此方法校准，请改用 AccurateRip 校准或换盘。",
  EAC_REF_WINDOW_TRUNCATED:
    "参考段读取不完整，请重试；若持续出现请更换参考盘。",
  EAC_REF_READ_FAILED:
    "以偏移 0 读取参考段音轨失败，请清洁光盘或检查光驱后重试。",
  EAC_REF_UNSTABLE:
    "两次读取结果不一致（可能读盘不稳定或盘面损伤），未给出偏移建议，请清洁光盘后重试。",
  EAC_REF_OFFSET_OUT_OF_RANGE:
    "计算出的读偏移超出允许范围（±2939 采样对），结果不可信，未给出建议。",
  // R114：自动校准（CD_AUTOCAL_*）
  CD_AUTOCAL_INVALID_DRIVE: "盘符无效，请重新选择光驱后重试。",
  CD_AUTOCAL_INVALID_OFFSET:
    "手动读偏移超出范围（±2939 采样对），请修正「音乐 CD」页的手动读偏移。",
  CD_AUTOCAL_NO_DISC:
    "光驱中没有光盘，自动校准需要放入音乐 CD（官方表和已保存校准可在无盘时查看）。",
  CD_AUTOCAL_DEVICE_NOT_READY: "光驱未就绪，请稍后重试或重新放入光盘。",
  CD_AUTOCAL_DEVICE_BUSY:
    "光驱正被其他程序占用，请关闭后再试。",
  CD_AUTOCAL_ACCESS_DENIED:
    "打开光驱被拒绝，请关闭占用光驱的程序后重试。",
  CD_AUTOCAL_NOT_AUDIO: "该光盘没有音频轨（不是 Audio CD），无法自动校准。",
  CD_AUTOCAL_DATA_DISC:
    "这是数据或视频光盘，不是音乐 CD，请换入普通商业音乐 CD。",
  CD_AUTOCAL_PROBE_FAILED:
    "读取光盘失败，请重新读取曲目；若持续失败请复制错误信息反馈。",
  CD_AUTOCAL_TOOL_MISSING:
    "缺少自动校准组件（cyanrip / flac），请前往「运行环境」安装后重试。",
  CD_AUTOCAL_AR_UNAVAILABLE:
    "AccurateRip 查询不可用（离线或服务器错误），请检查网络后重新校准，或使用 EAC 911 参考盘离线校准。",
  CD_AUTOCAL_NO_NETWORK:
    "当前无网络，无法云端校准；请检查网络，或插入 EAC 911 参考盘进行离线校准。",
  CD_AUTOCAL_DISC_NOT_LISTED:
    "该光盘未被 AccurateRip 收录，请换一张收录的商业 CD（非自刻盘）。",
  CD_AUTOCAL_EAC_NOT_LISTED:
    "该光盘不在 EAC 911 参考盘表中，请换一张表内商业 CD 或使用 AccurateRip 收录光盘。",
  CD_AUTOCAL_EAC_NO_MATCH:
    "命中 EAC 参考盘表但未匹配到 32 B 指纹（可能压片版本不同或盘面损伤），请清洁或更换光盘。",
  CD_AUTOCAL_EAC_AMBIGUOUS:
    "EAC 参考盘指纹出现多处匹配，无法确定偏移，请换一张表内光盘。",
  CD_AUTOCAL_AMBIGUOUS:
    "AccurateRip 返回多个候选偏移，不会自动采用；请换一张参考盘或手动选择。",
  CD_AUTOCAL_AR_NOT_VERIFIED:
    "AccurateRip 唯一候选未通过整轨复核，不会自动采用；建议换一张参考盘重试。",
  CD_AUTOCAL_AR_NO_MATCH:
    "搜索范围内未找到匹配偏移，请清洁光盘、更换参考盘或手动输入偏移。",
  CD_AUTOCAL_NO_USABLE_TRACKS:
    "没有可用于校准的音轨（过短、过长或缺少 Frame450 数据），请换一张常见商业 CD。",
  CD_AUTOCAL_NO_FRAME450_DATA:
    "AccurateRip 记录缺少 Frame450CRC，请换一张参考盘。",
  CD_AUTOCAL_NO_RESULT:
    "未获得可信读偏移，请换一张商业 CD 重试，或在「音乐 CD」页手动输入偏移。",
  CD_AUTOCAL_TIMEOUT:
    "自动校准超时（单步上限 60s），请清洁或更换光盘后重试。",
  CD_AUTOCAL_CALIBRATION_FAILED:
    "自动校准读盘或分析失败，请清洁光盘、降速或换盘后重试。",
  CD_AUTOCAL_READ_FAILED: "读盘失败，请清洁光盘或换盘后重试。",
  CD_AUTOCAL_EAC_UNSTABLE:
    "EAC 参考盘两次读取不一致（读盘不稳定或盘面损伤），未给出建议，请清洁后重试。",
  CD_AUTOCAL_CANCELLED: "自动校准已取消（未写入任何设置）。",
  CD_AUTOCAL_BUSY: "已有校准任务在运行，请等待完成或先取消。",
  CD_AUTOCAL_INTERNAL_ERROR:
    "自动校准出现内部错误，请重试；若持续出现，请复制错误信息反馈。",
});

/** 从后端错误字符串提取 CD 错误码（`[CODE] …`）。 */
export function cdErrorCode(message: string): string | null {
  return parseErrorCode(message);
}

/** 给 CD 错误码配一句可操作提示；无错误码/未知码返回 null。 */
export function describeCdError(message: string): string | null {
  const code = cdErrorCode(message);
  if (code === null) return null;
  return CD_ERROR_HINTS[code] ?? null;
}

/* ─── 格式化 ───────────────────────────────────────────────────────────── */

/** CD 帧数 → `mm:ss.ff`（75 帧/秒）。 */
export function framesToMsf(frames: number): string {
  if (!Number.isFinite(frames) || frames < 0) return "00:00.00";
  const total = Math.trunc(frames);
  const minutes = Math.floor(total / (75 * 60));
  const seconds = Math.floor(total / 75) % 60;
  const frac = total % 75;
  return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}.${String(frac).padStart(2, "0")}`;
}

/** CD 帧数 → `mm:ss`（TOC 表展示）。 */
export function framesToDuration(frames: number): string {
  if (!Number.isFinite(frames) || frames < 0) return "0:00";
  const totalSeconds = Math.round(frames / 75);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

export function trackKindLabel(track: CdTrackDto): string {
  return track.kind === "audio" ? tr("音频") : tr("数据");
}

export function tocSummary(toc: CdTocDto): string {
  const data = toc.dataTrackCount > 0 ? tr(" · {0} 数据轨", toc.dataTrackCount) : "";
  return tr("{0} 首曲目{1} · {2}", toc.audioTrackCount, data, framesToDuration(toc.totalFrames));
}

/** 读偏移建议的一句话说明（含未验证警示）。 */
export function offsetSuggestionText(offset: CdOffsetSuggestionDto): string {
  if (offset.available && offset.offset !== null) {
    const submissions = offset.submissions !== null ? tr("，{0} 次提交", offset.submissions) : "";
    const percent =
      offset.percent !== null ? tr("，一致率 {0}%", offset.percent.toFixed(0)) : "";
    const name = offset.matchedName !== null ? `（${offset.matchedName}）` : "";
    const table = offset.tableSource !== null ? tr("，表来源 {0}", offsetTableSourceLabel(offset.tableSource)) : "";
    return tr("建议读偏移 {0}{1}{2}{3}{4}{5}", offset.offset >= 0 ? "+" : "", offset.offset, submissions, percent, name, table);
  }
  return tr("官方偏移表未收录该光驱，抓轨将使用默认偏移 0（未验证）");
}

/** R93：偏移表来源中文标签（bundled/userTable/imported/autoSynced/manual）。 */
export function offsetTableSourceLabel(source: string | null | undefined): string {
  switch (source) {
    case "bundled":
      return tr("内置官方快照");
    case "userTable":
      return tr("用户表");
    case "imported":
      return tr("导入偏移表");
    case "autoSynced":
      return tr("公开表自动同步");
    case "manual":
      return tr("手动指定");
    default:
      return tr("未知来源");
  }
}

/** R93：偏移验证状态一行说明（结果页/log 摘要共用）。 */
export function offsetVerificationText(
  verified: boolean,
  tableSource: string | null,
  records: number | null,
  date: string | null,
): string {
  if (!verified) {
    return tr("未验证（手动覆盖或默认 0），AR/CTDB 不匹配不代表抓轨出错");
  }
  const source = tableSource !== null ? tr("，来源 {0}", offsetTableSourceLabel(tableSource)) : "";
  const count = records !== null ? tr("，{0} 条记录", records) : "";
  const snapshot = date !== null ? tr("，快照 {0}", date) : "";
  return tr("已验证（官方偏移表{0}{1}{2}）", source, count, snapshot);
}

interface CdVerificationPresentation {
  tone: "ok" | "warn" | "error" | "neutral";
  label: string;
  detail?: string;
  title: string;
}

const REPAIRED_TEST_COPY_LABEL = "Test & Copy 不适用";

export function cdTrackCopyPresentation(
  track: Pick<CdTrackResultDto, "copyOk" | "errors">,
  encodingSource: CdRipResultDto["encodingSource"],
): CdVerificationPresentation {
  if (encodingSource === "ctdbRepairedPcm") {
    return {
      tone: "neutral",
      label: tr(REPAIRED_TEST_COPY_LABEL),
      detail: track.errors > 0 ? tr("原始读盘 {0} 个错误", track.errors) : undefined,
      title: tr("Test & Copy 仅适用于原始读盘。最终 FLAC 使用 CTDB 修复后的音频，原始读盘记录见日志。"),
    };
  }
  if (track.copyOk) {
    return { tone: "ok", label: tr("无错误"), title: tr("原始光驱读取无未修正错误") };
  }
  return {
    tone: "warn",
    label: track.errors > 0 ? tr("{0} 个错误", track.errors) : tr("Copy 未通过"),
    title: tr("原始光驱读取未通过"),
  };
}

const VERIFICATION_COPY: Record<
  Exclude<CdArResultDto["outcome"] | CdCtdbResultDto["outcome"], "checksum_mismatch">,
  Pick<CdVerificationPresentation, "label" | "detail">
> = {
  verified: { get label() { return tr("精确匹配"); } },
  partial: { get label() { return tr("部分轨道匹配"); } },
  verified_offset: { get label() { return tr("跨压片匹配"); } },
  verified_with_warnings: { get label() { return tr("整盘匹配"); } },
  not_in_database: { get label() { return tr("数据库未收录"); }, get detail() { return tr("无法校验"); } },
  network_failure: { get label() { return tr("未校验"); }, get detail() { return tr("网络连接失败，无法据此判断抓轨质量"); } },
  rate_limited: { get label() { return tr("未校验"); }, get detail() { return tr("服务器限流"); } },
  unverified_offline: { get label() { return tr("未实时校验"); }, get detail() { return tr("离线或缓存结果"); } },
  cancelled: { get label() { return tr("未校验"); }, get detail() { return tr("已取消或查询预算耗尽"); } },
  server_error: { get label() { return tr("未校验"); }, get detail() { return tr("服务器错误"); } },
  redirect_rejected: { get label() { return tr("未校验"); }, get detail() { return tr("重定向被拒绝"); } },
  not_checked: { get label() { return tr("未校验"); } },
};

const VERIFICATION_TONES: Record<CdOutcomeBadge, CdVerificationPresentation["tone"]> = {
  green: "ok",
  yellow: "warn",
  red: "warn",
  gray: "neutral",
};

function verificationPresentation(
  result: CdArResultDto | CdCtdbResultDto,
  offsetVerified: boolean,
): CdVerificationPresentation {
  const { outcome, outcomeBadge, status, summary: title } = result;
  if (outcome === "checksum_mismatch") {
    if (!offsetVerified) {
      return { tone: "warn", label: tr("无法判定（偏移未验证）"), title };
    }
    if (outcomeBadge === "red" && (status === "notVerified" || status === "mismatch")) {
      return { tone: "error", label: tr("校验不通过"), title };
    }
    return { tone: "warn", label: tr("无法判定"), title };
  }

  const tone =
    outcomeBadge === "green" && outcome !== "verified" ? "warn" : VERIFICATION_TONES[outcomeBadge];
  return { ...VERIFICATION_COPY[outcome], tone, title };
}

export function arVerificationPresentation(
  ar: CdArResultDto,
  offsetVerified: boolean,
): CdVerificationPresentation {
  const presentation = verificationPresentation(ar, offsetVerified);
  const trackMatches = tr("{0}/{1} 轨匹配", ar.verifiedTracks, ar.totalTracks);
  if (ar.outcome === "verified" || ar.outcome === "partial") {
    presentation.detail = `${trackMatches} · confidence ${ar.maxConfidence}`;
  } else if (ar.outcome === "checksum_mismatch" && ar.status === "notVerified") {
    presentation.detail = trackMatches;
  }

  if (ar.message && !ar.summary.includes(ar.message)) {
    presentation.title += `\n${ar.message}`;
  }
  if (ar.message?.includes("[stale-cache-fallback]")) {
    presentation.detail = [presentation.detail, tr("过期缓存")].filter(Boolean).join(" · ");
  }
  return presentation;
}

const CTDB_TRACK_CRC_FAILED = "CD_ONLINE_CTDB_TRACK_CRC_VERIFY_FAILED";

export function ctdbVerificationPresentation(
  ctdb: CdCtdbResultDto,
  offsetVerified: boolean,
): CdVerificationPresentation {
  const presentation = verificationPresentation(ctdb, offsetVerified);
  if (ctdb.code === CTDB_TRACK_CRC_FAILED) {
    return {
      tone: "warn",
      label: tr("逐轨 CRC 复核未通过"),
      detail: tr("整盘 CTDBID 命中，但无法确认全部音轨一致"),
      title: ctdb.diagnostics ?? ctdb.summary,
    };
  }
  const { outcome, confidence, matchedOffset, trackCrcsChecked, trackCrcMismatches } = ctdb;
  if (
    outcome !== "verified" &&
    outcome !== "verified_offset" &&
    outcome !== "verified_with_warnings"
  ) {
    return presentation;
  }

  const details: string[] = [];
  if (outcome === "verified_offset") {
    if (matchedOffset != null) {
      const sign = matchedOffset > 0 ? "+" : "";
      details.push(tr("压片偏移 {0}{1} 采样对", sign, matchedOffset));
    }
    presentation.title +=
      tr("\n压片偏移用于匹配不同压片版本，符号可能与 AccurateRip 相反。请保留光驱读偏移设置。");
    if (!offsetVerified) presentation.title += tr("\n光驱读偏移仍待验证。");
  } else {
    details.push(tr("偏移 0"));
  }

  if (ctdb.trackCrcsAvailable && trackCrcsChecked && trackCrcMismatches != null) {
    details.push(
      trackCrcMismatches === 0
        ? tr("{0} 轨 CRC 一致", trackCrcsChecked)
        : tr("{0}/{1} 轨 CRC 有差异", trackCrcMismatches, trackCrcsChecked),
    );
  } else {
    details.push(tr("未比对逐轨 CRC"));
  }
  if (confidence !== null) details.push(`confidence ${confidence}`);
  presentation.detail = details.join(" · ");
  return presentation;
}

export function htoaLabel(htoa: CdHtoaDto): string {
  switch (htoa.status) {
    case "real":
      return tr("真实 HTOA{0}{1}", htoa.frames !== null ? tr("（{0} 帧）", htoa.frames) : "", htoa.exported ? tr("，已单独输出") : "");
    case "silentPregap":
      return tr("候选区间为静音 pregap（非 HTOA）");
    case "unverified":
      return tr("HTOA 候选无法核对 PCM（不认定）");
    case "notCandidate":
      return tr("无 HTOA");
  }
}

/**
 * P1-1：归档记录用 CTDB 标签。
 *
 * 绝不允许把「非零偏移命中」或「逐轨 CRC 有差异」混进无条件 `CTDB verified`：
 * 外部消费者/历史记录必须能区分精确通过与非精确跨压片命中。
 */
export function ctdbArchiveTag(ctdb: CdCtdbResultDto): string {
  if (ctdb.code === CTDB_TRACK_CRC_FAILED) return "CTDB track_crc_verify_failed";
  if (ctdb.status === "verified" && (ctdb.verifiedExact ?? true)) {
    return "CTDB verified";
  }
  if (ctdb.status === "verified_offset") {
    const offset = ctdb.matchedOffset;
    return offset !== null && offset !== undefined
      ? `CTDB verified_offset (${offset > 0 ? "+" : ""}${offset} sample pairs)`
      : "CTDB verified_offset";
  }
  if (ctdb.status === "verified_with_warnings") {
    const mismatches = ctdb.trackCrcMismatches ?? 0;
    return `CTDB verified_with_warnings (${mismatches} track CRC mismatch${
      mismatches === 1 ? "" : "es"
    })`;
  }
  return `CTDB ${ctdb.status}`;
}

export function cdArchiveVerificationSummary({
  accurateRip,
  ctdb,
  encodingSource,
}: Pick<CdRipResultDto, "accurateRip" | "ctdb" | "encodingSource">): string | null {
  const parts: string[] = [];
  const repaired = encodingSource === "ctdbRepairedPcm";
  if (repaired) parts.push(tr("CTDB 修复后 PCM"), tr(REPAIRED_TEST_COPY_LABEL));
  if (accurateRip !== null) {
    parts.push(`AR ${accurateRip.status} ${accurateRip.verifiedTracks}/${accurateRip.totalTracks}`);
  }
  if (ctdb !== null) {
    const tag = ctdbArchiveTag(ctdb);
    parts.push(repaired ? tr("原始读盘 {0}", tag) : tag);
  }
  return parts.length > 0 ? parts.join(" · ") : null;
}

/* ─── R99：实验性 CTDB 云端纠错（状态/徽标/可复制详情）──────────────────── */

/**
 * R99/R104：CTDB 云端纠错状态中文文案（稳定后端 status → 展示）。
 *
 * `applied` 仅在最终产物确实由 patched PCM 重编码时称「已应用」；修复成功但最终
 * 重编码回退（`usedForEncoding=false`）时只说明编码回退，不误称最终已使用修复。
 */
export function ctdbRepairStatusLabel(status: string, usedForEncoding: boolean): string {
  switch (status) {
    case "applied":
      return usedForEncoding
        ? tr("已应用修复（最终文件由修复后的音频编码）")
        : tr("修复成功但最终编码回退");
    case "failed":
      return tr("修复失败（最终文件使用原始读盘音频）");
    case "cancelled":
      return tr("已取消（最终文件使用原始读盘音频）");
    case "disabled":
      return tr("未启用");
    case "notConfirmed":
      return tr("未确认（未启用）");
    case "notInDatabase":
      return tr("数据库未收录（未应用修复）");
    case "noParity":
      return tr("无 parity 数据（未应用修复）");
    case "lowConfidence":
      return tr("confidence 过低（未应用修复）");
    case "notApplicable":
      return tr("不适用（无需修复）");
    default:
      return status;
  }
}

/** R104：最终产物 PCM 来源中文文案（`originalReadPcm` / `ctdbRepairedPcm`）。 */
export function ctdbRepairEncodingSourceLabel(source: string): string {
  switch (source) {
    case "ctdbRepairedPcm":
      return tr("CTDB 修复后 PCM");
    case "originalReadPcm":
      return tr("原始读盘 PCM");
    default:
      return source;
  }
}

/** R104：repair 通知分类（结果页横幅用；避免只靠 status 猜）。 */
export function ctdbRepairOutcomeKind(
  report: CdCtdbRepairResultDto,
): "applied" | "attempted" | "failed" | "notApplied" {
  // applied 必须同时「复核成功」且「真的用于最终编码」；最终重编码回退时不显示 applied。
  if (report.status === "applied" && report.usedForEncoding) return "applied";
  if (report.status === "applied" || report.attempts.length > 0) return "attempted";
  if (report.status === "failed" || report.status === "cancelled") return "failed";
  return "notApplied";
}

/** R99：CTDB 云端纠错徽标样式（ok/warn/error/neutral）。 */
export function ctdbRepairBadgeClass({ status, usedForEncoding }: CdCtdbRepairResultDto): string {
  switch (status) {
    case "applied":
      return usedForEncoding ? "ok" : "warn";
    case "failed":
      return "error";
    case "cancelled":
    case "notApplicable":
    case "disabled":
    case "notConfirmed":
    case "notInDatabase":
    case "noParity":
    case "lowConfidence":
      return "neutral";
    default:
      return "warn";
  }
}

/** R99：CTDB 云端纠错可复制详情（多行纯文本；不含 PCM，仅诊断字段）。 */
export function ctdbRepairDetailText(report: CdCtdbRepairResultDto): string {
  const matchedOffsetValue = report.matchedOffset;
  const matchedOffsetText =
    matchedOffsetValue === null || matchedOffsetValue === undefined
      ? "not matched"
      : `${matchedOffsetValue > 0 ? "+" : ""}${matchedOffsetValue}`;
  const arRecheck = report.arRecheck;
  const lines = [
    `status: ${report.status}${report.code !== null ? ` [${report.code}]` : ""}`,
    `message: ${report.message}`,
    `entryId: ${report.entryId ?? "-"}  confidence: ${report.confidence ?? "-"}  npar: ${report.npar ?? "-"}  stride: ${report.strideSymbols ?? "-"}`,
    `parityUrl: ${report.parityUrl ?? "-"}`,
    `offset: ${report.offset} samples (drive read offset)  correctedSymbols: ${report.correctedSymbols}  streamsWithErrors: ${report.streamsWithErrors}`,
    `matchedOffset: ${matchedOffsetText} (stereo sample pairs)`,
    `affectedSectors: ${report.affectedSectors.length > 0 ? report.affectedSectors.join(",") : "-"}`,
    `ctdbId: ${report.ctdbIdBefore ?? "-"} -> ${report.ctdbIdAfter ?? "-"}`,
    `trackCrcs: ${report.trackCrcsMatched ?? "-"}/${report.trackCrcsChecked ?? "-"}`,
    `arRecheck: ${
      arRecheck !== null
        ? `${arRecheck.afterSummary} (afterOutcome: ${arRecheck.afterOutcome})`
        : "-"
    }`,
    `usedForEncoding: ${report.usedForEncoding}${
      report.status === "applied" && !report.usedForEncoding
        ? tr("（最终编码已回退到原始读盘音频）")
        : ""
    }`,
  ];
  for (const file of report.patchedFiles) {
    lines.push(`patched: ${file.path} (${file.sizeBytes} B, sha256=${file.sha256 ?? "-"})`);
  }
  for (const attempt of report.attempts) {
    lines.push(
      `attempt: entry=${attempt.entryId ?? "-"} npar=${attempt.npar} result=${attempt.result} ${attempt.message}`,
    );
  }
  lines.push(`elapsedMs: ${report.elapsedMs}`);
  return lines.join("\n");
}

/* ─── R60：CATALOG / DiscID / 读偏移校验 ───────────────────────────────── */

/**
 * 归一化 UPC/EAN 输入（R60 Blocking 3；R63 Minor 6 放宽分隔符）。
 *
 * 与后端 `cd::cue` / `commands.rs` 的 `normalize_catalog` 同口径：
 * - 空/纯空白 → `""`（视为未填写，不写 CUE `CATALOG`）；
 * - 允许数字 + 空格/连字符分隔（如 `4-988009-123456`）：去掉分隔符后再判位数；
 * - 12 位 UPC → 左补 `0` 成 EAN-13；13 位数字 → 原样；
 * - 其它（含字母、位数不足/超长、MusicBrainz 厂牌目录号如 `SRCL-11800`）→ `null`
 *   （调用方应阻止提交/留空）。
 */
export function normalizeUpcEan(value: string): string | null {
  const trimmed = value.trim();
  if (trimmed === "") return "";
  // R63 Minor 6：仍严格拒收含字母的厂牌目录号；空格/连字符只是分隔符。
  if (!/^[\d\s-]+$/.test(trimmed)) return null;
  const digits = trimmed.replace(/[\s-]/g, "");
  if (!/^\d{12,13}$/.test(digits)) return null;
  return digits.length === 12 ? `0${digits}` : digits;
}

/**
 * DiscID（CDDB / AccurateRip）十六进制展示：8 位定长大写、前导零补齐（EAC 口径）。
 *
 * R63 Nit 8：负数入参按 u32 位模式归一（`>>> 0`），不再产出 `"000000-1"` 这类非法值。
 */
export function formatDiscIdHex(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return "—";
  return (Math.trunc(value) >>> 0).toString(16).toUpperCase().padStart(8, "0");
}

/** 手动读偏移允许范围（samples）。 */
export const MANUAL_OFFSET_MIN = -2000;
export const MANUAL_OFFSET_MAX = 2000;

/**
 * 解析手动读偏移输入（字符串态）。
 *
 * R60 Major 6：`<input>` 不拦截按钮提交；小数/超 i32 数值会直接触发无 `[CODE]` 的
 * serde 反序列化错误，`NaN` 会被 `JSON.stringify` 静默变成 `null`（退化为自动查表）。
 * R63 Minor 5：接受官方偏移表常见的 `+N` 形式（`/^[+-]?\d+$/`），`-0` 归一为 `0`。
 * 返回 `null` = 非法（调用方应阻止启动并提示），合法返回整数。
 */
export function parseManualOffset(input: string): number | null {
  const trimmed = input.trim();
  if (!/^[+-]?\d+$/.test(trimmed)) return null;
  const value = Number(trimmed);
  if (!Number.isInteger(value) || value < MANUAL_OFFSET_MIN || value > MANUAL_OFFSET_MAX) {
    return null;
  }
  // `-0` 归一为 `0`（JSON.stringify(-0) === "0"，但保持语义显式）。
  return value === 0 ? 0 : value;
}

export function offsetSourceLabel(source: string): string {
  switch (source) {
    case "table":
      return tr("官方表自动匹配");
    case "user":
      return tr("用户手动覆盖");
    case "calibration":
      return tr("自动校准");
    default:
      return tr("默认 0（未验证）");
  }
}

/** 依赖/工具状态摘要（CD 页顶部与启动前检查）。 */
export function toolStatusSummary(status: CdToolStatusDto | null): {
  ready: boolean;
  missing: string[];
  text: string;
} {
  if (status === null) {
    return { ready: false, missing: ["cyanrip", "flac"], text: tr("尚未检查 CD 工具状态") };
  }
  if (status.ready) {
    return { ready: true, missing: [], text: tr("cyanrip / flac 已就绪") };
  }
  const names = status.missing;
  return {
    ready: false,
    missing: status.missing,
    text: tr("缺少 {0}：请到「运行环境」页安装", names.join(" / ")),
  };
}

/** 绝对路径校验（Windows 盘符或 UNC；后端会再次校验）。 */
export function isAbsoluteWindowsPath(path: string): boolean {
  const trimmed = path.trim();
  if (trimmed === "") return false;
  if (/^[A-Za-z]:[\\/]/.test(trimmed)) return true;
  return /^\\\\[^\\]+\\/.test(trimmed);
}

/* ─── R89+ 多源元数据（来源徽标 / 候选摘要 / 曲目映射）──────────────────── */

/** 来源显示名（与后端 `MetadataSource::label` 同口径）。 */
export const CD_METADATA_SOURCE_LABELS: Record<CdMetadataSourceDto, string> = labels({
  musicBrainz: "MusicBrainz",
  discogs: "Discogs",
  itunes: "iTunes",
  appleMusic: "Apple Music（实验性）",
  spotify: "Spotify（实验性）",
  netease: "网易云音乐（实验性）",
});

/** 来源徽标展示名（实验性来源带标注）。 */
export function metadataSourceLabel(source: CdMetadataSourceDto): string {
  return CD_METADATA_SOURCE_LABELS[source] ?? source;
}

/** 来源徽标样式：实验性来源 warn，其余 neutral/ok 由候选状态决定。 */
export function metadataSourceBadgeClass(source: CdMetadataSourceDto): string {
  return source === "musicBrainz" ? "ok" : source === "appleMusic" || source === "spotify" || source === "netease" ? "warn" : "neutral";
}

/** 候选一行摘要（不伪造缺失字段）。 */
export function metadataCandidateSummary(candidate: CdMetadataCandidateDto): string {
  const parts: string[] = [];
  if (candidate.artist !== null && candidate.artist.trim() !== "") parts.push(candidate.artist);
  if (candidate.date !== null && candidate.date.trim() !== "") parts.push(candidate.date);
  if (candidate.country !== null && candidate.country.trim() !== "") parts.push(candidate.country);
  if (candidate.trackCount !== null) parts.push(tr("{0} 轨", candidate.trackCount));
  if (candidate.format !== null && candidate.format.trim() !== "") parts.push(candidate.format);
  if (candidate.label !== null && candidate.label.trim() !== "") parts.push(candidate.label);
  if (candidate.barcode !== null && candidate.barcode.trim() !== "") parts.push(tr("条码 {0}", candidate.barcode));
  if (candidate.scoreReasons.length > 0) parts.push(candidate.scoreReasons.join("；"));
  parts.push(tr("评分 {0}", candidate.score));
  return parts.join(" · ");
}

/** 候选是否对应当前选中（后端 `source`/`id` 组合）。 */
export function isSameCandidate(
  candidate: CdMetadataCandidateDto,
  selection: { source: CdMetadataSourceDto; id: string } | null,
): boolean {
  if (selection === null) return false;
  return candidate.source === selection.source && candidate.id === selection.id;
}

/** 切换候选时保留本次探测已查询的来源，详情字段使用最新响应。 */
export function mergeMetadataSelection(
  current: CdMetadataDto | null,
  detail: CdMetadataDto,
): CdMetadataDto {
  const candidates = new Map<string, CdMetadataCandidateDto>();
  for (const candidate of [...(current?.candidates ?? []), ...detail.candidates]) {
    candidates.set(`${candidate.source}:${candidate.id}`, candidate);
  }
  const sources = new Map(
    [...(current?.sources ?? []), ...detail.sources].map((source) => [source.source, source]),
  );
  return { ...detail, candidates: [...candidates.values()], sources: [...sources.values()] };
}

/**
 * 完整曲目表按 TOC 轨号或本碟曲目序号映射，缺失曲名留空。
 */
export function mapMetadataTrackTitles(
  audioTrackNumbers: number[],
  tracks: CdMetadataTrackDto[],
): Record<number, string> {
  if (tracks.length !== audioTrackNumbers.length) return {};
  const byNumber = new Map(tracks.map((track) => [track.number, track]));
  if (byNumber.size !== tracks.length) return {};
  const usesTocNumbers = audioTrackNumbers.every((number) => byNumber.has(number));
  const usesDiscOrdinals = audioTrackNumbers.every((_, index) => byNumber.has(index + 1));
  if (!usesTocNumbers && !usesDiscOrdinals) return {};

  const titles: Record<number, string> = {};
  audioTrackNumbers.forEach((trackNumber, index) => {
    const track = byNumber.get(usesTocNumbers ? trackNumber : index + 1);
    if (track !== undefined && track.title !== null && track.title.trim() !== "") {
      titles[trackNumber] = track.title;
    }
  });
  return titles;
}

/* ─── R94：读偏移校准向导（实验性）────────────────────────────────────── */

/** 校准阶段中文标签（`cdcal://event.phase`）。 */
export const CD_CAL_PHASE_LABELS: Record<string, string> = labels({
  preparing: "准备（读取曲目 / 查询参考表）",
  ar_lookup: "查询 AccurateRip",
  reading: "偏移 0 读取参考段",
  analyzing: "扫描指纹 / 候选偏移",
  verifying: "复核（整轨 AR / 重复读稳定）",
  done: "完成",
  error: "失败",
  cancelled: "已取消",
});

export function cdCalibrationPhaseLabel(phase: string): string {
  return CD_CAL_PHASE_LABELS[phase] ?? phase;
}

export function isCdCalibrationTerminalPhase(phase: string): boolean {
  return phase === "done" || phase === "error" || phase === "cancelled";
}

/** R113：校准方法（`accurate_rip` = AR 参考盘联网；`eac_reference` = EAC 离线指纹）。 */
export type CdCalibrationMethod = "accurate_rip" | "eac_reference";

export function isEacReferenceMethod(method: string | null | undefined): boolean {
  return method === "eac_reference";
}

/** 校准方法展示名。 */
export function cdCalibrationMethodLabel(method: string | null | undefined): string {
  return isEacReferenceMethod(method)
    ? tr("EAC 离线参考盘（实验性）")
    : tr("AccurateRip 参考盘（联网）");
}

/** 校准方法说明（UI 卡片副标题）。 */
export function cdCalibrationMethodHint(method: string | null | undefined): string {
  return isEacReferenceMethod(method)
    ? tr("离线模式：放入 EAC 911 参考盘表收录的实体 CD 即可校准")
    : tr("联网模式：放入任意 AccurateRip 数据库收录的商业 CD 即可校准");
}

/** 校准设置状态徽标（已校准/手动确认/自动匹配；R113 区分 AR/EAC 来源）。 */
export function cdCalibrationStatusBadge(
  status: CdCalibrationStatusDto | null | undefined,
): { tone: "ok" | "warn" | "neutral"; text: string; summary: string | null } {
  if (status === null || status === undefined) {
    return { tone: "neutral", text: tr("未检查"), summary: null };
  }
  if (status.warning !== null) {
    return { tone: "warn", text: tr("设置读取失败"), summary: status.warning };
  }
  const record = status.record;
  if (record === null) {
    return {
      tone: "neutral",
      text: tr("自动匹配"),
      summary: tr("未保存校准记录，将自动匹配官方 DriveOffsets 表（未收录则使用 0 且标注未验证）"),
    };
  }
  const isEac = record.origin === "eac_reference_disc_calibration";
  if (record.verified) {
    return {
      tone: "ok",
      text: isEac ? tr("已校准（EAC 参考盘）") : tr("已校准（AR 命中）"),
      summary: record.summary,
    };
  }
  if (isEac) {
    return { tone: "warn", text: tr("EAC 参考盘（暂定未验证）"), summary: record.summary };
  }
  return { tone: "warn", text: tr("手动确认（未验证）"), summary: record.summary };
}

/** 候选偏移的一句话（offset/submissions/percent；percent 来自 R93 HTML 数据源）。 */
export function cdOffsetCandidateText(candidate: CdOffsetCandidateDto): string {
  const submissions = tr("提交 {0} 次", candidate.submissions);
  const percent =
    candidate.percent === null
      ? tr("一致率 —（该表无百分比数据）")
      : tr("一致率 {0}%", candidate.percent.toFixed(0));
  return `${candidate.offset >= 0 ? "+" : ""}${candidate.offset}（${submissions}，${percent}）`;
}

/** 建议偏移的一句话（含校验状态与未验证徽标语义；R113 区分 AR/EAC 方法）。 */
export function cdCalibrationSuggestionText(suggestion: CdCalibrationSuggestionDto): string {
  if (isEacReferenceMethod(suggestion.method)) {
    const matches = suggestion.fingerprintMatches ?? 0;
    const verified = suggestion.confidence > 0;
    return tr("建议读偏移 {0}{1}：EAC 参考盘 32 B 指纹唯一命中 {2} 处（{3}/{4} 条表记录）{5}", suggestion.offset >= 0 ? "+" : "", suggestion.offset, matches, suggestion.tracksConfirmed, suggestion.tracksTotal, verified ? tr("，已与已知偏移交叉验证") : tr("，暂定（未验证，请真机确认）"));
  }
  const verify = suggestion.arFullTrackVerified
    ? tr("AR 整轨复核通过（confidence {0}）", suggestion.confidence)
    : tr("未通过整轨 AR 复核（未验证）");
  return tr("建议读偏移 {0}{1}：{2}（{3}/{4} 轨 Frame450 命中）", suggestion.offset >= 0 ? "+" : "", suggestion.offset, verify, suggestion.tracksConfirmed, suggestion.tracksTotal);
}

/** 校准结果状态徽标。 */
export function cdCalibrationResultBadge(status: string): {
  tone: "ok" | "warn" | "error" | "neutral";
  text: string;
} {
  switch (status) {
    case "unique":
      return { tone: "ok", text: tr("唯一命中（待确认）") };
    case "multiple":
      return { tone: "warn", text: tr("多候选（需人工判断）") };
    case "no_match":
      return { tone: "warn", text: tr("无命中") };
    case "cancelled":
      return { tone: "neutral", text: tr("已取消") };
    case "timed_out":
      return { tone: "warn", text: tr("超时") };
    case "error":
      return { tone: "error", text: tr("失败") };
    default:
      return { tone: "neutral", text: status };
  }
}

/* ─── R114：自动校准（优先级 fallback + 落盘缓存）────────────────────────── */

/** 自动校准来源中文标签（后端 source 协议字符串 → 展示文本）。 */
export function autoOffsetSourceLabel(source: string | null | undefined): string {
  switch (source) {
    case "user_override":
      return tr("手动固定偏移");
    case "drive_offsets_table":
      return tr("官方 DriveOffsets 表精确匹配");
    case "saved_calibration":
      return tr("已保存的已验证校准");
    case "accurate_rip":
      return tr("本次 AccurateRip 校准已验证");
    case "eac_reference":
      return tr("EAC 911 参考盘校准");
    case "manual_suggestion":
      return tr("未验证建议（需确认）");
    case "default_zero":
      return tr("回退 0（未验证）");
    default:
      return source ?? tr("未知来源");
  }
}

/** 自动校准结局徽标。 */
export function cdAutoCalibrationStatusBadge(status: string): {
  tone: "ok" | "warn" | "error" | "neutral";
  text: string;
} {
  switch (status) {
    case "resolved_offline":
      return { tone: "ok", text: tr("已解析（无需重复校准）") };
    case "calibrated":
      return { tone: "ok", text: tr("已校准并保存") };
    case "tentative":
      return { tone: "warn", text: tr("EAC 暂定（未自动采用）") };
    case "fallback":
      return { tone: "warn", text: tr("未获得可信偏移") };
    case "cancelled":
      return { tone: "neutral", text: tr("已取消") };
    case "error":
      return { tone: "error", text: tr("失败") };
    default:
      return { tone: "neutral", text: status };
  }
}

/** 自动校准状态卡标题（按来源/结局给出用户可读结论）。 */
export function cdAutoCalibrationHeadline(dto: {
  status: string;
  source: string;
  offset: number | null;
  verified: boolean;
  adopted: boolean;
}): string {
  const offsetText =
    dto.offset === null ? "" : tr("读偏移 {0}{1}", dto.offset >= 0 ? "+" : "", dto.offset);
  switch (dto.status) {
    case "resolved_offline":
      if (dto.source === "drive_offsets_table") {
        return tr("官方表匹配：{0}（已验证）", offsetText);
      }
      if (dto.source === "saved_calibration") {
        return tr("已保存校准：{0}（已验证）", offsetText);
      }
      if (dto.source === "user_override") {
        return tr("使用你固定输入的读偏移：{0}", offsetText);
      }
      return offsetText;
    case "calibrated":
      return tr("本次校准已验证：{0}", offsetText);
    case "tentative":
      return tr("EAC 参考盘暂定：{0}（未自动采用）", offsetText);
    case "fallback":
      return tr("未获得可信读偏移（请按提示换盘/重试）");
    case "cancelled":
      return tr("自动校准已取消");
    case "error":
      return tr("自动校准失败");
    default:
      return offsetText;
  }
}

/** 自动校准时间/来源副标题（如「最近一次：2026-11-29…」）。 */
export function cdAutoCalibrationTimestamp(value: string | null | undefined): string | null {
  if (value === null || value === undefined || value.trim() === "") return null;
  return value;
}
