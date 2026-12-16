/** 桌面和 WebUI 的媒体路径由后端按所在系统做最终校验。 */
export function isAbsoluteMediaPath(path: string): boolean {
  const value = path.trim();
  if (/[\0\r\n]/.test(value)) return false;
  return value.startsWith("/") || /^[A-Za-z]:[\\/]/.test(value) || /^\\\\[^\\]+\\[^\\]+/.test(value);
}

/** 备份工具需要自行创建最终目录。这里只生成待确认的路径。 */
export function newOutputPath(parent: string, prefix: string, time = Date.now()): string {
  const separator = parent.startsWith("/") ? "/" : "\\";
  return parent.replace(/[\\/]+$/, "") + separator + prefix + "-" + time;
}
