/**
 * 导航映射统一在 {@link TAB_ALIASES} 中维护，任务行按来源直接定位到工作区。
 *
 * 现有口径（保持行为不变）：
 * - 旧版「播放 / 抓取 / CD 抓轨」页面以及 MakeMKV 整盘备份工作流都归并到「光盘」页
 *   （完整 BDMV 原盘备份在光盘页 DiscRipPanel，高级页已移除备份卡），统一映射 `media`；
 * - 「运行日志」不再是导航页（改为顶栏日志弹窗）：`App.navigate` 会在归一化之前拦截
 *   `logs` 并打开弹窗；映射表仍把 `logs` 兜底到 `media`，保证任何调用方都不会落到不存在的页；
 * - 未登记的值（未来新增 section）一律兜底到「光盘」页。
 */

/**
 * 当前左侧导航页 id；同时也是 keep-alive `page-slot` 的键（首次访问后常驻挂载，切页不卸载）。
 */
export type ActiveTabId = "media" | "automatic" | "history" | "disc" | "advanced" | "deps";

/**
 * 旧版页面 / 全局任务目标 section → 当前导航页 id 的**唯一**映射表。
 *
 * 查不到的值由调用方统一兜底到「光盘」页（`media`）。
 */
export const TAB_ALIASES: Readonly<Record<string, ActiveTabId>> = {
  // 现役导航页（identity 映射）
  media: "media",
  automatic: "automatic",
  history: "history",
  disc: "disc",
  advanced: "advanced",
  deps: "deps",
  // 已归并到「光盘」页的旧版页面 / 任务目标
  makemkv: "media",
  play: "media",
  rip: "media",
  cd: "media",
  // 运行日志已改为顶栏弹窗（App.navigate 先拦截），归一化时兜底到「光盘」页
  logs: "media",
};
