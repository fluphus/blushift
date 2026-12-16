/**
 * R87 W-PageState：跨页面切换保留「只读探测摘要」的模块级缓存。
 *
 * 背景（E2E WARN 3）：`App.tsx` 切页采用条件渲染，页面组件卸载后组件内 state 全部丢失，
 * 光盘页探测结果 / CD 页 TOC / MakeMKV 隐藏 list 光驱列表回到页面就变回「尚未探测」，
 * 用户易误解为设备失效。R87 采用本代码库既有的低风险模式（同 `CdPanel.lastPresentedJobId`
 * 模块级标记）：只缓存**只读探测结果摘要 + 探测时间**，组件重新挂载时作为初始值恢复并标注
 * 「上次探测」，绝不缓存进行中的任务/进度/表单，也不伪造新探测。
 *
 * 过期边界（诚实性）：
 * - 缓存不会感知「在其它页面期间插/弹盘」——恢复值始终附带探测时间，UI 必须标注「可能已过期」；
 * - 弹出/换盘（页面挂载时的事件）、用户重新探测、探测失败等路径会显式清空对应缓存；
 * - 不缓存 SCSI 详细诊断、元数据查询、抓取任务等重状态（切页后重新探测/查询即可）。
 */

import type { CdProbeDto, DiscInfoDto, MakemkvCliDrivesDto } from "./types";

/** 光盘页最近一次识别摘要（按盘符保留，切页后恢复）。 */
export interface DiscProbeSnapshot {
  /** 按盘符的最近识别结果（多驱并发时每个盘各自缓存）。 */
  byDrive: Record<string, DiscInfoDto>;
  /** 最近一次选中的光驱盘符。 */
  selected: string | null;
  /** 当前选中光驱的最近识别结果（与 `selected` 对应）。 */
  last: DiscInfoDto | null;
  /** 最近一次探测时间（恢复后 UI 显示「上次探测于…」）。 */
  at: Date | null;
}

/** CD 页最近一次 TOC 探测摘要。 */
export interface CdProbeSnapshot {
  /** TOC 所属盘符（只有与当前选中盘符一致时才恢复）。 */
  drive: string;
  probe: CdProbeDto;
  at: Date;
}

/** MakeMKV 工具页最近一次隐藏 list 光驱列表摘要。 */
export interface MakemkvDrivesSnapshot {
  result: MakemkvCliDrivesDto;
  at: Date;
}

/** 光盘页探测缓存（模块级；App 切页卸载组件后仍保留）。 */
export const discProbeCache: DiscProbeSnapshot = {
  byDrive: {},
  selected: null,
  last: null,
  at: null,
};

/** CD 页 TOC 缓存（模块级）。 */
export const cdProbeCache: { last: CdProbeSnapshot | null } = { last: null };

/** MakeMKV 工具页光驱列表缓存（模块级）。 */
export const makemkvDrivesCache: { last: MakemkvDrivesSnapshot | null } = { last: null };

/** 清空光盘页缓存（探测失败/弹盘/换盘等路径；不用于组件卸载）。 */
export function clearDiscProbeCache(): void {
  discProbeCache.byDrive = {};
  discProbeCache.selected = null;
  discProbeCache.last = null;
  discProbeCache.at = null;
}

/** 清空 CD 页 TOC 缓存（换盘/弹盘/探测失败等路径）。 */
export function clearCdProbeCache(): void {
  cdProbeCache.last = null;
}

/** 清空 MakeMKV 光驱列表缓存。 */
export function clearMakemkvDrivesCache(): void {
  makemkvDrivesCache.last = null;
}
