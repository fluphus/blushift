import type { DiscGuide, DiscGuideMatch } from "./types.ts";
import type { Language } from "../i18n/locale.ts";
import { tr } from "../i18n/text.ts";

const preferredCodes: Record<Language, readonly string[]> = {
  "zh-CN": ["zho", "chi", "zh", "cmn"],
  en: ["eng", "en"],
  ja: ["jpn", "ja"],
};

export function discIdentity(guide: DiscGuide | undefined, language: Language) {
  const labels = guide?.labels?.filter((item) => item.name.trim()) ?? [];
  const preferred = labels.find((item) =>
    preferredCodes[language].includes(item.language.toLowerCase().split(/[-_]/, 1)[0]));
  const label = preferred ?? labels[0];
  const edition = guide?.edition;
  const name = preferred?.name.trim() || edition?.name.trim() || label?.name.trim() || "";
  const disc = label?.number ? label.total
    ? tr("第 {0} / {1} 张", label.number, label.total)
    : tr("第 {0} 张", label.number)
    : edition?.disc ?? "";
  return {
    name,
    disc: disc !== name ? disc : "",
    keyword: name.replace(/\s+\(\d{4}\)$/, ""),
    detail: [edition ? "TheDiscDB · " + edition.release : "", ...labels.map((item) => item.name)].filter(Boolean).join("\n"),
  };
}

export function guideTitle(match: DiscGuideMatch | null | undefined) {
  if (!match) return "";
  if (match.kind !== "Episode" || !match.episode || match.season == null) return match.name.trim();
  const pad = (n: number) => String(n).padStart(2, "0");
  const code = "S" + pad(match.season) + "E" + pad(match.episode);
  if (match.endEpisode) return code + "–E" + pad(match.endEpisode) + " · " + tr("连播版");
  return [code, match.name.trim()].filter(Boolean).join(" · ");
}

export function guideOptions(guide?: DiscGuide) {
  const choices = new Map(guide?.matches.map((match) => [match.titleId, match]));
  const groups = guide?.groups ?? [];
  const recommended = guide?.recommendedIds ?? [];
  const summary = !guide ? "" : guide.ambiguousEdition ? tr("多个版本相似，请核对标题")
    : guide.matches.some((m) => m.kind === "Special") ? tr("含未编号的特别篇，请核对选片")
    : guide.needsReview ? tr("请核对所选视频")
    : guide.strategy === "episode" ? tr("建议保存 {0} 集", recommended.length)
    : guide.strategy === "movie" ? tr("已识别正片")
    : guide.strategy === "compilation" ? tr("连播版，可在保存后拆分") : "";
  const names = new Map<number, string>();
  for (const [id, item] of choices) names.set(id, guideTitle(item));
  for (const group of groups) {
    if (!names.get(group.compilation)) names.set(group.compilation, tr("连播版"));
  }
  return { choices, names, summary, groups };
}
