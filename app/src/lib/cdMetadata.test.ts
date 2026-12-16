// 运行：node app/src/lib/cdMetadata.test.ts
import { mapMetadataTrackTitles, mergeMetadataSelection } from "./cd.ts";
import type { CdMetadataCandidateDto, CdMetadataDto, CdMetadataTrackDto } from "./types.ts";

function equal(actual: unknown, expected: unknown, name: string): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(`${name}，预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(actual)}`);
  }
}

function track(number: number, title: string | null): CdMetadataTrackDto {
  return { number, title, artist: null, durationMs: null, isrc: null };
}

equal(mapMetadataTrackTitles([1, 2], [track(1, "A"), track(2, "B"), track(3, "C")]), {}, "拒绝截取专辑前两轨");
equal(mapMetadataTrackTitles([1, 2], [track(1, "A")]), {}, "拒绝不完整的曲目列表");
equal(mapMetadataTrackTitles([1, 2], [track(1, "A"), track(1, "B")]), {}, "拒绝重复轨号");
equal(mapMetadataTrackTitles([1, 2], [track(1, "A"), track(3, "C")]), {}, "拒绝不连续的轨号");
equal(mapMetadataTrackTitles([2, 4], [track(4, "B"), track(2, "A")]), { 2: "A", 4: "B" }, "按真实 TOC 轨号填入");
equal(mapMetadataTrackTitles([2, 4], [track(2, null), track(1, "A")]), { 2: "A" }, "兼容本碟序号并保留空曲名");

const mb: CdMetadataCandidateDto = {
  source: "musicBrainz", id: "mb-release", kind: "release", title: "MB Album",
  artist: null, date: null, country: null, trackCount: 2, score: 0, scoreReasons: [],
  releaseStatus: null, format: null, label: null, catalogNumber: null, barcode: null,
  artworkUrl: null, sourceUrl: null, experimental: false,
};
const itunes = { ...mb, source: "itunes", id: "123", title: "iTunes Album" } as const;
const discogs = { ...mb, source: "discogs", id: "123", title: "Discogs Album" } as const;
const original: CdMetadataDto = {
  toc: { leadoutLba: 45_000, audioTrackCount: 2, dataTrackCount: 0, totalFrames: 45_000, tracks: [] },
  discIds: { arId1: null, arId2: null, cddbId: null, mbDiscid: "local", audioTracks: 2, accurateRipUrl: null },
  accurateRip: { id1: null, id2: null, cddb: null, audioTracks: 2, databaseUrl: null },
  musicbrainz: { status: "found", discid: "local", message: null, releases: [], bestReleaseMbid: mb.id },
  cover: null,
  ctdbToc: null,
  fetchedAt: "initial",
  candidates: [mb, itunes, discogs],
  selected: { candidate: itunes, tracks: [track(1, "A"), track(2, "B")], warnings: [] },
  sources: [
    { source: "musicBrainz", status: "found", message: null },
    { source: "itunes", status: "found", message: null },
    { source: "discogs", status: "found", message: null },
  ],
  warnings: ["previous warning"],
};

const mbDetail = { ...mb, title: "New MB Album" };
const selection: CdMetadataDto = {
  ...original,
  fetchedAt: "selection",
  candidates: [mbDetail],
  selected: { candidate: mbDetail, tracks: [track(1, "MB track")], warnings: [] },
  sources: [{ source: "musicBrainz", status: "found", message: "refreshed" }],
  warnings: [],
};
const merged = mergeMetadataSelection(original, selection);
equal(merged.candidates, [mbDetail, itunes, discogs], "切换 MB 后可切回 iTunes 或 Discogs");
equal(merged.sources, [...selection.sources, ...original.sources.slice(1)], "保留其他来源的查询状态");
equal(merged.selected, selection.selected, "应用新选中的详情");
equal(merged.warnings, [], "清除先前选择的告警");
equal(original.candidates, [mb, itunes, discogs], "保留原响应");

const searchedAlbum = { ...itunes, id: "456", title: "From search" };
const fromSearch: CdMetadataDto = {
  ...selection,
  candidates: [searchedAlbum],
  selected: { candidate: searchedAlbum, tracks: [], warnings: [] },
};
equal(mergeMetadataSelection(merged, fromSearch).candidates, [mbDetail, itunes, discogs, searchedAlbum], "保留按名称搜索后选中的专辑");

console.log("CD 元数据曲目映射和来源切换测试通过");
