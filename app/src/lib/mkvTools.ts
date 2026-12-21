import { labels } from "../i18n/text.ts";
import type { ChapterToolStatusDto } from "./types.ts";

export type MkvToolPurpose = "chapters" | "split" | "environment";

/** 仅明确返回 false 时提示缺失，旧宿主省略的辅助工具状态视为未知。 */
export function missingMkvTools(status: ChapterToolStatusDto | null, purpose: MkvToolPurpose) {
  const showHelpers = purpose === "environment" || (purpose === "split" && status?.mkvmergeAvailable === true);
  const needMerge = purpose !== "chapters" && status?.mkvmergeAvailable === false;
  const needPropedit = purpose !== "split" && status?.available === false;
  const needExtract = showHelpers && status?.mkvextractAvailable === false;
  const needFlac = showHelpers && status?.flacAvailable === false;
  return { needMerge, needPropedit, needExtract, needFlac, needMkv: needMerge || needPropedit || needExtract };
}

// 兼容仍会把 Windows 版 flac 标为可安装的旧宿主。
export function supportsFlacPackage(platform: string | null) {
  return platform === "windows-x86_64";
}

const sourceLabels: Readonly<Record<string, string>> = labels({
  env_override: "环境变量",
  configured_directory: "指定目录",
  program_files: "%ProgramFiles%\\MKVToolNix",
  program_files_x86: "%ProgramFiles(x86)%\\MKVToolNix",
  app_deps: "应用依赖目录",
  portable_deps: "便携依赖目录",
  registry: "Windows 注册表",
  path: "PATH",
});

export function mkvToolSourceLabel(source?: string | null, fallback?: string | null) {
  return (source && sourceLabels[source]) || fallback?.trim() || source || "";
}

/** WebUI 只能检测工具，安装、修复和目录设置必须在服务端完成。 */
export const MKV_SERVER_TOOL_HINTS: Readonly<Record<string, string>> = labels({
  MKVTOOLNIX_DAMAGED: "请在服务器上修复 MKVToolNix。",
  MKVPROPEDIT_NOT_FOUND: "请在服务器上安装包含 mkvpropedit 的 MKVToolNix。",
  MKVMERGE_NOT_FOUND: "请在服务器上安装包含 mkvmerge 的 MKVToolNix。",
  MKVEXTRACT_NOT_FOUND: "请在服务器上安装或修复 MKVToolNix，确保 mkvextract 与 mkvmerge 在同一目录。",
  FLAC_NOT_FOUND: "请在服务器上安装 flac，并将其加入 Blushift 服务的 PATH。",
});
