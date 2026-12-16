/**
 * R87 W-UHD：未部署 LibMMBD 时的 UHD/蓝光 AACS 播放失败可操作引导。
 *
 * 背景（E2E WARN 1）：未部署 LibMMBD 时对 UHD 点「播放菜单」，mpv 进程能启动、UI 显示
 * 「运行中/IPC 已连接/占用 F:」，但没有播放窗口；mpv 日志里有
 * `[bd] AACS encryption detected but cannot find libaacs.` /
 * `No protocol handler found to open URL bd://menu`，UI 没有任何可操作提示（运行环境页部署
 * LibMMBD 后恢复正常）。
 *
 * 本文件只做**只读文本判别**：从 `player_status.log_tail` 里识别已知的 AACS/解密桥缺失
 * 日志特征，返回可操作引导；不伪造成功、不把「没找到」当成「已部署」，也不改变任何探测结论。
 */

/** 运行环境页部署 LibMMBD 的固定引导文案（DiscPanel/PlayerPanel 复用）。 */
export const LIBMMBD_DEPLOY_GUIDE =
  "播放加密蓝光和 UHD 蓝光依赖 MakeMKV 的 libmmbd64.dll（部署到 mpv 目录后生效）。请前往「运行环境」的 LibMMBD 卡片点击「部署 LibMMBD」（仅从本机 MakeMKV 复制），完成后重新播放菜单。";

/** 已知「解密桥缺失」的 mpv 日志特征（大小写不敏感；只认明确指向 AACS/libaacs/BD 打开失败的行）。 */
const AACS_LOG_PATTERNS: ReadonlyArray<RegExp> = [
  /cannot\s+find\s+libaacs/i,
  /AACS\s+encryption\s+detected/i,
  /No\s+protocol\s+handler\s+found\s+to\s+open\s+URL\s+'?bd:\/\//i,
  /Failed\s+to\s+open\s+'?bd:\/\//i,
  /libbdplus.*(cannot|failed|not\s+found|unable)/i,
  /cannot\s+(load|open).*libbdplus/i,
];

/**
 * 从 mpv 日志尾部识别「AACS/解密桥缺失」失败迹象。
 *
 * @returns 命中的原始日志行（去重、最多 2 条，供 UI 作为诊断展示）；未命中返回 `null`。
 *
 * 判别边界（宁缺毋滥）：
 * - 只在**明确**出现 libaacs/AACS encryption/**bd:// 打开失败**时返回；普通视频/正常播放的
 *   `[bd]` 日志不会命中；
 * - 只读日志文本，不判断进程是否已退出（调用方结合 `player_status.running` 展示不同措辞）。
 */
export function findAacsBridgeFailureLog(logTail: readonly string[]): string | null {
  const hits: string[] = [];
  for (const line of logTail) {
    if (line.trim() === "") continue;
    if (AACS_LOG_PATTERNS.some((pattern) => pattern.test(line))) {
      const trimmed = line.trim();
      if (!hits.includes(trimmed)) hits.push(trimmed);
      if (hits.length >= 2) break;
    }
  }
  return hits.length === 0 ? null : hits.join("\n");
}
