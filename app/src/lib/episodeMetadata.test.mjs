import { test } from "node:test";
import assert from "node:assert/strict";
import { bangumiEpisodes, planEpisodes, ripEpisodeTargets, splitEpisodeTargets, tmdbEpisodes } from "./episodeMetadata.ts";
import { formatSplitFileNameWithTitle, matchOnlineEpisodeTitles, suggestAnimeChapterStride } from "./mkvSplit.ts";

const files = ["t00", "t03"].map((name) => ({ fileName: name + ".mkv", path: "/rips/" + name + ".mkv" }));
const ids = [0, 3].map((titleId) => ({ titleId }));
const bindings = new Map(files.map((file, i) => [file.path, ids[i]]));
const catalog = {
  id: 22, showTitle: "北极星", source: "Bangumi", season: 2,
  episodes: bangumiEpisodes({ episodes: [
    { episodeType: 0, number: 5, title: "Arrival", titleCn: "抵达" },
    { episodeType: 1, number: 5, title: "SP" },
    { episodeType: 0, number: 0, title: "Recap" },
    { episodeType: 0, number: 6, title: "Night" },
    { episodeType: 0, number: 8, title: "Home" },
  ] }),
};
const targets = ripEpisodeTargets(files.toReversed(), bindings, ids, false);

test("动画 BD 按实际文件和标题绑定第 5、6 集，保留重试前顺序", () => {
  const plan = planEpisodes(catalog, targets, 5, new Map());
  assert.equal(plan.valid, true);
  assert.deepEqual(plan.entries.map((e) => [e.path, e.season, e.episode, e.title]), [
    [files[0].path, 2, 5, "抵达"], [files[1].path, 2, 6, "Night"],
  ]);
  assert.equal(planEpisodes(catalog, targets, 6, new Map()).valid, false);
  const partial = ripEpisodeTargets([files[1]], bindings, ids, true);
  assert.equal(planEpisodes(catalog, partial, 5, new Map()).entries[0].episode, 6);
  const uncertain = ripEpisodeTargets([files[1]], new Map(), ids, true);
  assert.equal(planEpisodes(catalog, uncertain, 5, new Map()).valid, false);
  assert.equal(planEpisodes(catalog, uncertain, 5, new Map([[files[1].path, 8]])).valid, true);
});

test("逐个指定反序、跳集，跳过花絮时不消耗集号", () => {
  const order = new Map([[files[0].path, 8], [files[1].path, 5]]);
  assert.deepEqual(planEpisodes(catalog, targets, 5, order).entries.map((e) => e.episode), [8, 5]);
  const extras = ripEpisodeTargets([files[0], { path: "/rips/sp.mkv" }, files[1]], new Map(), [], false);
  const skip = planEpisodes(catalog, extras, 5, new Map([["/rips/sp.mkv", "skip"]]));
  assert.deepEqual(skip.entries.map((e) => e.episode), [5, 6]);
  assert.equal(planEpisodes(catalog, targets, 5, new Map([[files[0].path, 6]])).valid, false);
});

test("TMDB 季号、简介和集名传到 NFO，拆集文件名沿用所选季", () => {
  const episodes = tmdbEpisodes({ seasonNumber: 2, episodes: [
    { seasonNumber: 1, episodeNumber: 5, name: "错季" },
    { seasonNumber: 2, episodeNumber: 5, name: "青空", overview: "海边", airDate: "2026-10-01" },
    { seasonNumber: 2, episodeNumber: 6, name: "微风" },
  ] });
  const plan = planEpisodes({ ...catalog, episodes }, targets, 5, new Map());
  assert.equal(plan.entries[0].plot, "海边");
  assert.equal(plan.entries[0].aired, "2026-10-01");
  assert.equal(formatSplitFileNameWithTitle("stem_s01e", "北极星", 5, plan.entries[0].title, 2, 2),
    "北极星 - S02E05 - 青空.mkv");
  assert.equal(formatSplitFileNameWithTitle("stem_s01e", "北极星", 1, "", 2, 0), "北极星 - S00E01.mkv");
});

test("48 分钟连播用实际章节点推荐两集，40 分钟正片加 8 分钟花絮不套用", () => {
  const minute = 60e9;
  const scan = (cut) => ({ totalDurationNs: 48 * minute, chapters: [
    0, 2, 8, 13, 22, cut, cut + 1, cut + 2, cut + 4, cut + 6,
  ].map((m) => ({ startNs: m * minute })) });
  assert.equal(suggestAnimeChapterStride(scan(24)).chaptersPerEpisode, 5);
  assert.equal(suggestAnimeChapterStride(scan(40)), null);
  const split = splitEpisodeTargets([{ ...files[1], index: 1 }, { ...files[0], index: 0 }]);
  assert.deepEqual(planEpisodes(catalog, split, 5, new Map()).entries.map((e) => e.path), files.map((t) => t.path));
});

test("只在片段、时长、产物都吻合时跳过全部播放，并按片段顺序排列单集", () => {
  const all = { path: "/rips/all.mkv", fileName: "all.mkv" };
  const titles = [
    { id: 7, segmentMap: "42, 100,43", durationSeconds: 2880 },
    { id: 0, segmentMap: "43", durationSeconds: 1440 },
    { id: 3, segmentMap: "00042,100", durationSeconds: 1440 },
  ];
  const match = () => ripEpisodeTargets([all, ...files], new Map([...bindings, [all.path, { titleId: 7 }]]),
    [{ titleId: 7 }, ...ids], false, titles);
  const result = planEpisodes(catalog, match(), 5, new Map());
  assert.deepEqual(result.entries.map((e) => [e.path, e.episode]), [[files[1].path, 5], [files[0].path, 6]]);
  assert.equal(result.rows.at(-1).episode, "skip");
  assert.equal(result.valid, true);
  titles[0].durationSeconds = 2990;
  assert.ok(!match().some((t) => t.compilation));
  titles[0].durationSeconds = 2880;
  titles[0].segmentMap = "42,100,44";
  assert.ok(!match().some((t) => t.compilation));
});

test("系列 OVA 的两种来源都只读取特别篇，普通季同号不能混入", () => {
  const sp = bangumiEpisodes({ episodes: [
    { episodeType: 0, number: 1, title: "EP" },
    { episodeType: 1, number: 1, title: "OVA" },
  ] }, true);
  const special = tmdbEpisodes({ seasonNumber: 0, episodes: [
    { seasonNumber: 0, episodeNumber: 1, name: "OVA" },
    { seasonNumber: 1, episodeNumber: 1, name: "EP" },
  ] });
  for (const episodes of [sp, special]) {
    const result = planEpisodes({ ...catalog, season: 0, episodes }, targets.slice(0, 1), 1, new Map());
    assert.equal(result.valid, true);
    assert.equal(result.entries[0].season, 0);
    assert.equal(result.entries[0].title, "OVA");
  }
});

test("重号、缺集、无集名不能顺延或写盘", () => {
  const duplicate = [...catalog.episodes, catalog.episodes[0]];
  const bad = [duplicate, [{ episodeNumber: 5, title: "" }], [{ episodeNumber: 5.5, title: "特典" }]];
  for (const episodes of bad) {
    assert.equal(planEpisodes({ ...catalog, episodes }, targets, 5, new Map()).valid, false);
    assert.equal(matchOnlineEpisodeTitles([{ episodeNumber: 5, segmentIds: ["s"] }], episodes,
      { matchMode: "by_number", lang: "orig" }).matchedCount, 0);
  }
});
