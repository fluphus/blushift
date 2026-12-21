import { test } from "node:test";
import assert from "node:assert/strict";
import { captureMode, captureName, datedCapture, isStagedCapture, restoredTargets, resumeVideos } from "./captureHistory.ts";
import { episodeGroups, guidedTargets, guideSeries, planEpisodes } from "./episodeMetadata.ts";
import { discIdentity, guideOptions, guideTitle } from "./discGuide.ts";
import { defaultSelectedTitleIds } from "./bdrip.ts";

test("自动任务只记录最终目录，手动输出不因相似文件夹名被忽略", () => {
  assert.ok(isStagedCapture("D:\\output\\_incoming\\album"));
  assert.ok(isStagedCapture("/media/_incoming/run"));
  assert.equal(isStagedCapture("/media/not_incoming/album"), false);
  assert.equal(isStagedCapture("/media/_incoming-shows"), false);
});

const match = (titleId, episode, name, endEpisode = null) => ({
  titleId, episode, season: 1, endEpisode, name, kind: "Episode", chapterNames: [],
});

test("混合盘按季独立匹配，正片和特别篇不互相占号，OVA 缺号时需手选", () => {
  const matches = [
    { ...match(1, 5, "Short"), season: 0 }, match(2, 9, "Next"),
    { ...match(3, 1, "OVA 1"), season: 0 }, match(4, 8, "First"),
    { ...match(5, null, "Credits"), kind: "Extra", season: null },
  ];
  const files = matches.map((item, slot) => ({
    path: "/media/" + item.titleId + ".mkv", fileName: item.name, titleId: item.titleId, slot,
  }));
  const groups = episodeGroups(guidedTargets(files, matches), "Show");
  assert.deepEqual(groups.map((g) => [g.series.season, g.series.start]), [[1, 8], [0, 1]]);
  assert.deepEqual(groups.map((g) => g.files.map((file) => file.titleId)), [[4, 2, 5], [3, 1]]);
  for (const { files, series } of groups) {
    const plan = planEpisodes(series.catalog, files, series.start, new Map());
    assert.equal(plan.valid, true);
    assert.deepEqual(plan.entries.map((entry) => [entry.season, entry.episode]),
      series.season === 1 ? [[1, 8], [1, 9]] : [[0, 1], [0, 5]]);
  }
  const unknown = { ...match(1, null, "OVA"), season: 0, kind: "Special" };
  const only = guidedTargets(files.slice(0, 1), [unknown]);
  assert.equal(guideSeries(only, "Example").season, 0);
  const specials = groups[1].series.catalog;
  assert.equal(planEpisodes(specials, only, 1, new Map()).valid, false);
  const manual = planEpisodes(specials, only, 1, new Map([[files[0].path, 5]]));
  assert.equal(manual.valid, true);
  assert.equal(manual.entries[0].episode, 5);
  assert.ok(guideOptions({ matches: [unknown] }).summary.includes("特别篇"));
});
const matches = [
  match(30, 17, "Take Care"), match(41, 18, "First-Class Mage Exam"), match(17, 19, "Well-Laid Plans"),
  match(15, 17, "Season 1 Episodes 17–19", 19),
  { titleId: 7, kind: "Other", name: "Credits", season: null, episode: null, endEpisode: null, chapterNames: [] },
];
const guide = {
  labels: [
    { language: "eng", name: "English", number: 1, total: 2 },
    { language: "jpn", name: "日本語", number: 1, total: 2 },
  ],
  groups: [{ compilation: 15, parts: [30, 41, 17] }],
  edition: { name: "Frieren (2023)", release: "BD", disc: "Disc 1" },
  recommendedIds: [30, 41, 17], matches, strategy: "episode",
};
const record = {
  jobId: "bd-1", name: "", edition: guide.edition, titleIds: [7, 15, 17, 30, 41],
  mode: "mkv", outcome: "success", destination: "/media/one",
  files: matches.toReversed().map((m) => ({ titleId: m.titleId, path: "/media/one/t" + m.titleId + ".mkv", metadata: m })),
};

test("盘内标题按语言选择，未命中时使用发行版，保留原始文件名以供核对", () => {
  assert.equal(discIdentity(guide, "ja").name, "日本語");
  assert.equal(discIdentity(guide, "en").keyword, "English");
  assert.equal(discIdentity(guide, "zh-CN").keyword, "Frieren");
  assert.equal(captureName(record), "Frieren (2023)");
  assert.equal(datedCapture("?", "en"), "?");
  assert.match(guideTitle(matches[3]), /S01E17–E19/);
  assert.equal(guideOptions(guide).names.get(30), "S01E17 · Take Care");
  const titles = matches.map((m) => ({ id: m.titleId, durationSeconds: 1482, suspectedFake: m.titleId === 17 }));
  assert.deepEqual(defaultSelectedTitleIds(titles, undefined, guide), [30, 41]);
  assert.deepEqual(defaultSelectedTitleIds(titles, 20, guide), []);
  assert.deepEqual(defaultSelectedTitleIds(titles, undefined, { recommendedIds: [] }), []);
});

test("只将本次验证通过的文件恢复为分集，跳过连播和花絮，保留缺集和手工跳集", () => {
  const files = resumeVideos({ record, available: [true, true, true, false, true] });
  const rows = restoredTargets(files, record);
  const series = guideSeries(rows, record.edition.name);
  assert.equal(series.start, 17);
  const plan = planEpisodes(series.catalog, rows, series.start, new Map());
  assert.equal(plan.valid, true);
  assert.deepEqual(plan.entries.map((e) => [e.path, e.episode]), [
    ["/media/one/t30.mkv", 17], ["/media/one/t17.mkv", 19],
  ]);
  const skip = planEpisodes(series.catalog, rows, 17, new Map([[rows[0].path, "skip"]]));
  assert.deepEqual(skip.entries.map((e) => e.episode), [19]);
  const clash = planEpisodes(series.catalog, rows, 17, new Map([[rows[0].path, 19]]));
  assert.equal(clash.valid, false);
});

test("盘表没有集名时仍可填写，重新分配后名称跟随集号", () => {
  const source = [match(2, 17, ""), match(4, 18, "")];
  const files = source.map((guideMatch, slot) => ({ path: "/clips/" + slot + ".mkv", slot, guideMatch }));
  const series = guideSeries(files, "Example");
  assert.ok(series.catalog);
  const first = planEpisodes(series.catalog, files, 17, new Map());
  assert.equal(first.valid, false);
  const fixed = planEpisodes(series.catalog, files, 17, new Map([[files[0].path, 18], [files[1].path, 17]]),
    new Map([[17, " Edited "], [18, "Other"]]));
  assert.equal(fixed.valid, true);
  assert.deepEqual(fixed.entries.map((e) => [e.episode, e.title]), [[18, "Other"], [17, "Edited"]]);
});

test("拆分记录只包含导出片段，丢失的中间集不会改变后续集号", () => {
  const split = {
    ...record, origin: "split", outcome: "success", titleIds: [],
    files: ["A", "B", "C"].map((name) => ({ path: "/media/" + name + ".mkv", titleId: null, metadata: null })),
  };
  const checked = { record: split, available: [true, false, true] };
  const targets = restoredTargets(resumeVideos(checked), split);
  assert.deepEqual(targets.map((item) => [item.fileName, item.slot]), [["A.mkv", 0], ["C.mkv", 2]]);
  assert.equal(captureMode(split), "无损拆分");
});

test("重复输出、异盘编号、设备路径与未完成记录不能带入旧章名", () => {
  const original = record.files[0];
  const paths = (files) => resumeVideos({ record: { ...record, files }, available: files.map(() => true) });
  assert.deepEqual(paths([original, original]), []);
  assert.deepEqual(paths([{ ...original, path: "/tmp/../a.mkv" }]), []);
  assert.deepEqual(paths([{ ...original, path: "//share/a.mkv" }]), []);
  assert.deepEqual(paths([{ ...original, path: "/tmp/a.xml" }]), []);
  assert.equal(paths([{ ...original, metadata: matches[0] }])[0].metadata, null);
  assert.equal(paths([original, { ...original, path: "/tmp/b.mkv" }])[0].titleId, null);
  assert.deepEqual(resumeVideos({ record, available: [] }), []);
  assert.deepEqual(resumeVideos({ record: { ...record, outcome: "failed" }, available: [true] }), []);
  assert.equal(guideSeries(restoredTargets([{ ...original, titleId: null, metadata: null }], null), ""), null);
});
