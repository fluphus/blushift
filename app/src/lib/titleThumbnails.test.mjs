import { test } from "node:test";
import assert from "node:assert/strict";
import {
  canAutoThumbnail, missingThumbnailItems, rankedThumbnailTitles,
  thumbnailBase, thumbnailCacheKey, THUMBNAIL_LOOKUP_SIZE,
} from "./titleThumbnails.ts";
import { isThumbnailCapableTitle, THUMBNAIL_MAX_ITEMS_PER_BATCH } from "./bdrip.ts";

function title(id, durationSeconds = 600, extra = {}) {
  return {
    id, sourceMpls: 800 + id, durationSeconds, segmentMap: "1,2", sizeBytes: 123456,
    videoResolution: "1080p", videoStreams: 1, suspectedFake: false, ...extra,
  };
}

function list(titles = [title(0)], extra = {}) {
  return {
    source: "disc:0", drive: "F", disc: { discId: "样片/movie", name: "vol1", mediaKind: "blu_ray" },
    titles, hk: {}, ...extra,
  };
}

test("缓存绑定盘片和整份标题表，不随勾选、探测耗时或返回顺序变化", () => {
  const dto = list([title(0), title(1)]);
  const key = thumbnailCacheKey(dto, "disc");
  assert.match(key, /^list-[a-f0-9]{16}$/);
  assert.equal(key, thumbnailCacheKey({ ...dto, cached: true, elapsedMs: 800, titles: dto.titles.toReversed() }, "disc"));
  for (const field of ["sizeBytes", "durationSeconds", "segmentMap", "sourceMpls", "videoResolution"]) {
    assert.notEqual(key, thumbnailCacheKey(list([title(0), { ...title(1), [field]: "different" }]), "disc"));
  }
  assert.notEqual(key, thumbnailCacheKey({ ...dto, disc: { ...dto.disc, discId: "另一张盘" } }, "disc"));
  const noId = { ...dto, disc: { ...dto.disc, discId: " " } };
  assert.equal(thumbnailCacheKey(noId, "disc"), null);
  assert.equal(thumbnailCacheKey(noId, "dev"), null);
  assert.ok(thumbnailCacheKey(noId, "iso"));
});

test("空列表、无来源、错盘和不支持的媒体不发起请求，使用本次列表的媒体提示", () => {
  assert.equal(thumbnailBase(list([]), "disc", "F", ""), null);
  assert.equal(thumbnailBase(list(), "disc", "G", ""), null);
  assert.equal(thumbnailBase(list(), "iso", "", "  "), null);
  assert.equal(thumbnailBase(list(undefined, { disc: { mediaKind: "cd" } }), "disc", "F", ""), null);
  const dvd = list([title(0, 100, { sourceMpls: null })], { disc: { mediaKind: "dvd", discId: "dvd" } });
  const request = thumbnailBase(dvd, "disc", "F", "");
  assert.equal(request.mediaKind, "dvd");
  assert.equal(request.uhd, false);
  assert.equal(request.drive, "F");
  assert.equal(request.path, undefined);
});

test("只允许桌面本地非 UHD 来源空闲补图，远端、光驱、设备和解密不确定的来源只查缓存", () => {
  const dto = list();
  const eligible = (kind, path, data = dto, web = false) =>
    canAutoThumbnail(thumbnailBase(data, kind, "F", path), data, web);
  assert.equal(eligible("iso", "C:/film.iso"), true);
  assert.equal(eligible("file", "D:\\video\\BDMV"), true);
  assert.equal(eligible("iso", "C:/film.iso", dto, true), false);
  assert.equal(eligible("disc", ""), false);
  assert.equal(eligible("dev", "F:"), false);
  for (const path of ["/mnt/bluray", "\\\\nas\\test", "\\\\.\\F:", "\\\\?\\F:\\", "D:/media/../film"]) {
    assert.equal(eligible("file", path), false);
  }
  for (const data of [
    list([title(0, 900, { videoResolution: "3840x2160" })]),
    { ...dto, disc: { ...dto.disc, discType: "Ultra HD Blu-ray" } },
    { ...dto, disc: { ...dto.disc, mediaKind: "unknown" } },
    { ...dto, hk: { attempted: true } }, { ...dto, killUnconfirmed: true }, { ...dto, salvaged: true },
  ]) assert.equal(eligible("iso", "D:/film.iso", data), false);
});

test("缓存未命中优先已选正片，一次最多两张单帧，跳过可疑轨、无视频、无时长和缺失映射", () => {
  const dto = list([
    title(0, 6000), title(1, 10), title(2, 2000), title(3, 8000, { suspectedFake: true }),
    title(4, 9000, { sourceMpls: null }), title(5, null), title(6, 7200, { videoStreams: 0 }),
  ]);
  const ranked = rankedThumbnailTitles(dto, new Set([1, 2, 3, 4]), false);
  assert.deepEqual(ranked.map((t) => t.id), [2, 1, 3, 6, 0, 5]);
  const batch = missingThumbnailItems(ranked, new Set([1]), "auto");
  assert.deepEqual(batch.map((t) => t.titleId), [2, 0]);
  assert.ok(batch.every((item) => item.positionsSeconds.length === 0));
  assert.deepEqual(missingThumbnailItems(ranked, new Set([0, 1, 2]), "auto"), []);
  assert.deepEqual(missingThumbnailItems(ranked, new Set([0, 1, 2]), "quick").map((t) => t.titleId), [3, 6]);
  assert.deepEqual(dto.titles.map((t) => t.id), [0, 1, 2, 3, 4, 5, 6]);
});

test("批量限制与后端一致，DVD 与蓝光的非法映射不会拖累整个批次", () => {
  assert.equal(isThumbnailCapableTitle(title(99, 60, { sourceMpls: null }), "dvd"), true);
  assert.equal(isThumbnailCapableTitle(title(100, 60, { sourceMpls: null }), "dvd"), false);
  assert.equal(isThumbnailCapableTitle(title(1), "dvd"), false);
  assert.equal(isThumbnailCapableTitle(title(1, 60, { sourceMpls: 100000 }), "blu_ray"), false);
  assert.equal(isThumbnailCapableTitle(title(1, Infinity), "blu_ray"), false);
  const dto = list(Array.from({ length: 120 }, (_, id) => title(id)));
  const ranked = rankedThumbnailTitles(dto, new Set([105]), false);
  assert.equal(ranked[0].id, 105);
  assert.equal(missingThumbnailItems(ranked, new Set(), "auto").length, 2);
  assert.equal(missingThumbnailItems(ranked, new Set(), "all").length, THUMBNAIL_MAX_ITEMS_PER_BATCH);
  assert.ok(THUMBNAIL_LOOKUP_SIZE <= THUMBNAIL_MAX_ITEMS_PER_BATCH);
});
