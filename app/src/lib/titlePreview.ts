/**
 * 影碟菜单与「预览」的 URL / mpv 参数构造（纯函数：无 IPC、无副作用）。
 *
 * 标题预览约束：
 * - **不猜测**：没有 `sourceMpls`（源 playlist）且标题不是 DVD 标题时返回明确失败原因，
 *   由 UI 禁用按钮并展示原因（绝不用「最长标题/第一个标题」代替）；
 * - **只用白名单参数**：唯一追加的参数是 `--bluray-device=` / `--dvd-device=`
 *   （`crates/blushift-engine/src/player.rs::ALLOWED_EXTRA_OPTION_NAMES` 已登记）。
 *   直接播放指定标题，**不加** `--disc-menu`（不进入菜单）、**不加**
 *   `--fullscreen`/`--no-osc`（窗口模式、保留 OSC 以便拖动/确认内容），
 *   不产生任何危险或任意参数；
 * - **设备租约语义**与后端 `player.rs::playback_drive_with` 同口径：
 *   物理光盘（`--bluray-device=F:` / `--dvd-device=F:` 或 dev 盘符设备）会占用该盘
 *   `playback` 播放租约（见返回的 `occupiedDrive`）；ISO / BDMV 目录等**非整设备**来源
 *   不占用设备租约。租约的申请/释放由后端播放会话负责（`player_start` / `player_stop` /
 *   mpv 自主退出），本模块不申请、不释放。
 *
 * 只依赖本地纯函数，可以用
 * Node.js 内置的 TypeScript type-stripping 直接跑单测：
 * `node app/src/lib/titlePreview.test.ts`（Node ≥ 22.18）。
 */

import { tr } from "../i18n/text.ts";
import { formatDriveBadge, normalizeDriveId } from "./format.ts";
import { isAbsoluteMediaPath } from "./mediaPaths.ts";
import type { BdMediaKind, BdSourceKind } from "./types";

/** 两个播放入口共用设备路径和全屏菜单选项，让后端能按光驱取得播放租约。 */
export function discMenuPlan(drive: string, isDvd: boolean) {
  const id = normalizeDriveId(drive);
  if (!id) throw new Error(tr("请重新选择光驱后播放。"));
  const device = formatDriveBadge(id);
  return {
    url: isDvd ? "dvd://menu" : "bd://menu",
    extraArgs: [
      "--disc-menu=yes", isDvd ? `--dvd-device=${device}` : `--bluray-device=${device}`,
      "--no-osc", "--no-osd-bar", "--fullscreen=yes",
    ],
  };
}

/** 预览无法构造时的稳定原因码（前端 `describeTitlePreviewError` 配提示）。 */
export type TitlePreviewErrorCode =
  | "PREVIEW_MISSING_MPLS"
  | "PREVIEW_INVALID_DRIVE"
  | "PREVIEW_INVALID_SOURCE";

/** 预览 URL 类型：`bd` = `bd://mpls/<N>`；`dvd` = `dvd://<titleId>`。 */
export type TitlePreviewKind = "bd" | "dvd";

/** 可直接交给 `playerStart` 的预览计划（窗口模式）。 */
export interface TitlePreviewPlan {
  kind: TitlePreviewKind;
  /** 交给 `player_start` 的 url。 */
  url: string;
  /** 交给 `player_start` 的 extraArgs（当前恒为单个设备参数）。 */
  extraArgs: string[];
  /**
   * 预览会占用的物理光驱标识（`F` 或 `sr0`）；ISO/BDMV 目录等不占租约为 `null`。
   *
   * 注意：仅表示「后端会话会申请该盘 `playback` 租约」，租约实际释放由播放会话负责
   * （`player_stop` 或 mpv 退出后由后端 `on_exit` 释放，见 `player.rs`）。
   */
  occupiedDrive: string | null;
  /** 人类可读摘要（toast / 预览会话卡展示）。 */
  label: string;
}

/** 构造结果：成功给计划；失败给稳定原因码 + 可直接展示的中文原因。 */
export type TitlePreviewPlanResult =
  | { ok: true; plan: TitlePreviewPlan }
  | { ok: false; code: TitlePreviewErrorCode; reason: string };

/** `titlePreviewPlan` 输入（全部来自抓取页当前来源 + 标题表一行）。 */
export interface TitlePreviewPlanInput {
  /** 当前来源种类（R81：disc / iso / file / dev）。 */
  sourceKind: BdSourceKind;
  /** 物理光驱盘符（仅 `sourceKind === "disc"` 使用；可带冒号/小写）。 */
  drive: string;
  /** `iso` / `file` / `dev` 来源值（绝对路径或设备名）。 */
  sourceValue: string;
  /** 标题列表返回的盘类型（`DiscTitlesDto.disc.mediaKind`）。 */
  mediaKind: BdMediaKind;
  /** 标题源 playlist 编号（`BdTitleDto.sourceMpls`；`null` = MakeMKV 未给出）。 */
  sourceMpls: number | null;
  /** 标题 id（`BdTitleDto.id`；DVD 用作 `dvd://<titleId>`）。 */
  titleId: number;
}

/** 解析设备和光驱标识，兼容 Windows 设备路径。 */
function driveLetterFromValue(value: string): string | null {
  let text = value.trim();
  if (/^dev:/i.test(text)) text = text.slice(4);
  if (text.startsWith("\\\\.\\")) text = text.slice(4);
  else if (text.startsWith("\\\\?\\")) text = text.slice(4);
  return normalizeDriveId(text);
}

/** 标题 id 合法性（MakeMKV title id 从 0 开始）。 */
function isValidTitleId(titleId: number): boolean {
  return Number.isInteger(titleId) && titleId >= 0;
}

/** mpv 设备参数目标（`--bluray-device=` / `--dvd-device=` 的值）与占用的光驱。 */
type DeviceTarget =
  | { ok: true; device: string; occupiedDrive: string | null }
  | { ok: false; code: TitlePreviewErrorCode; reason: string };

/**
 * 解析 mpv 设备参数值：
 * - `disc`：光驱标识转为 `F:` 或 `/dev/sr0`（整设备，占租约）；
 * - `iso` / `file`：绝对路径原样传给 `--*-device`（非整设备，不占租约）；
 * - `dev`：OS 设备名原样传递（盘符形式会占租约，其它设备名不占）。
 */
function resolveDeviceTarget(input: TitlePreviewPlanInput): DeviceTarget {
  if (input.sourceKind === "disc") {
    const drive = driveLetterFromValue(input.drive);
    if (drive === null) {
      return {
        ok: false,
        code: "PREVIEW_INVALID_DRIVE",
        reason:
          tr("[PREVIEW_INVALID_DRIVE] 请重新选择光驱后预览。"),
      };
    }
    return { ok: true, device: formatDriveBadge(drive), occupiedDrive: drive };
  }

  const value = input.sourceValue.trim();
  if (input.sourceKind === "iso" || input.sourceKind === "file") {
    if (!isAbsoluteMediaPath(value)) {
      return {
        ok: false,
        code: "PREVIEW_INVALID_SOURCE",
        reason: tr("[PREVIEW_INVALID_SOURCE] {0}来源需为完整路径，请选择来源并读取视频列表。", input.sourceKind === "iso" ? tr("ISO 镜像") : tr("BDMV/VIDEO_TS 目录")),
      };
    }
    // ISO / BDMV 目录不是整设备访问：后端 `playback_drive_with` 不会申请设备租约。
    return { ok: true, device: value, occupiedDrive: null };
  }

  // dev：OS 设备名（`F:` / `\\.\F:` / `/dev/sr0`）。
  if (value === "") {
    return {
      ok: false,
      code: "PREVIEW_INVALID_SOURCE",
      reason: tr("[PREVIEW_INVALID_SOURCE] 设备来源为空，请填写设备名（如 F:）后再预览。"),
    };
  }
  return { ok: true, device: value, occupiedDrive: driveLetterFromValue(value) };
}

/**
 * 构造「预览单个标题」的 mpv URL / 参数（窗口模式；直接播放指定标题）。
 *
 * 映射规则（不猜测）：
 * 1. `mediaKind === "dvd"` → `dvd://<titleId>` + `--dvd-device=<光驱/路径>`；
 * 2. 否则必须有 `sourceMpls` → `bd://mpls/<sourceMpls>` + `--bluray-device=<光驱/路径>`
 *    （BD 与 UHD 相同；`sourceMpls` 为 MakeMKV playlist 编号，如 800 ↔ 00800.mpls）；
 * 3. 其它（无 mpls 且非 DVD）→ 失败，UI 禁用按钮并展示原因。
 *
 * 设备租约：物理光盘 / dev 盘符 → `occupiedDrive` 非 null（后端会占用该盘 `playback`
 * 租约，与抓取/探测同盘互斥）；ISO / BDMV 目录 → `null`（不占租约）。
 */
export function titlePreviewPlan(input: TitlePreviewPlanInput): TitlePreviewPlanResult {
  if (!isValidTitleId(input.titleId)) {
    return {
      ok: false,
      code: "PREVIEW_INVALID_SOURCE",
      reason: tr("[PREVIEW_INVALID_SOURCE] 标题编号无效，无法预览。"),
    };
  }

  const isDvd = input.mediaKind === "dvd";
  const sourceMpls = input.sourceMpls;
  const hasMpls =
    sourceMpls !== null && Number.isInteger(sourceMpls) && (sourceMpls as number) >= 0;

  // 先判定「该标题能不能映射」——这是每行按钮禁用的主因（不猜最长/第一个标题）。
  if (!isDvd && !hasMpls) {
    return {
      ok: false,
      code: "PREVIEW_MISSING_MPLS",
      reason: tr("[PREVIEW_MISSING_MPLS] 标题 #{0} 缺少播放列表且不是 DVD，无法直接预览。", input.titleId),
    };
  }

  const target = resolveDeviceTarget(input);
  if (!target.ok) return target;

  if (isDvd) {
    // mpv `dvd://N`：N 直接作为 0 起始 track（mpv 0.42 的 `stream_dvdnav.c`：
    // 解析后 `priv->track = N`，选择时 `dvdnav_title_play(track + 1)`），与 MakeMKV
    // `BdTitleDto.id`（Title #0 起）同口径 → 直接使用 titleId，不做 ±1 偏移。
    return {
      ok: true,
      plan: {
        kind: "dvd",
        url: `dvd://${input.titleId}`,
        extraArgs: [`--dvd-device=${target.device}`],
        occupiedDrive: target.occupiedDrive,
        label: tr("DVD 标题 #{0}（dvd://{1}）", input.titleId, input.titleId),
      },
    };
  }

  // mpv `bd://mpls/<N>` 选择 `<N>.mpls` playlist（见 mpv 手册的视频 URL 说明）；
  // MakeMKV 的 title 0 与 playlist 编号互不影响，必须按源 mpls 精确映射。
  const mpls = sourceMpls as number;
  return {
    ok: true,
    plan: {
      kind: "bd",
      url: `bd://mpls/${mpls}`,
      extraArgs: [`--bluray-device=${target.device}`],
      occupiedDrive: target.occupiedDrive,
      label: tr("蓝光/UHD 标题 #{0}（bd://mpls/{1}）", input.titleId, mpls),
    },
  };
}
