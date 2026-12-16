import { test } from "node:test";
import assert from "node:assert/strict";
import {
  compareThumbnailFrames, compareThumbnailPixels, defaultSelectedTitleIds,
  selectSuspiciousTitles, suspiciousFrameSeconds, titleChoices,
} from "./bdrip.ts";

function title(id, durationSeconds, suspectedFake = false) {
  return { id, durationSeconds, suspectedFake };
}

test("默认选择和时长快捷按钮排除假轨及无效时长，允许标题零", () => {
  const titles = [
    title(4, 8000, true), title(2, 6500), title(0, 6500), title(8, 600),
    title(5, null), title(1, 599), title(3, Infinity),
  ];
  assert.equal(titleChoices(titles).longest.id, 0);
  assert.deepEqual(titleChoices(titles).features, [2, 0, 8]);
  assert.deepEqual(defaultSelectedTitleIds(titles), [2, 0, 8]);
  assert.deepEqual(defaultSelectedTitleIds([title(0, 0), title(1, 5, true), title(2, null)]), []);
  assert.deepEqual(defaultSelectedTitleIds([title(1, 45), title(0, 300), title(2, 720, true)]), [0]);
});

test("大量近似时长的播放列表不预选，不修改手动选择的候选集", () => {
  const titles = Array.from({ length: 20 }, (_, id) => title(id, 5000 + id));
  assert.deepEqual(defaultSelectedTitleIds(titles, 20), []);
  assert.equal(titleChoices(titles).features.length, 20);
  assert.equal(titles.some((item) => item.suspectedFake), false);
});

test("相近时长按统一分母成对抽帧，跳过短到无法取样的标题", () => {
  const titles = [title(4, 970), title(3, 1000), title(1, 2, true)];
  assert.deepEqual(selectSuspiciousTitles(titles).candidates.map((item) => item.id), [3, 4]);
  assert.equal(selectSuspiciousTitles(titles, 1).overflow, true);
  assert.deepEqual(suspiciousFrameSeconds(100), [20, 50, 80]);
  for (const seconds of [undefined, null, NaN, -1, 0, 1, 2, 3]) {
    assert.deepEqual(suspiciousFrameSeconds(seconds), []);
  }
});

function pixels(green) {
  const data = new Uint8ClampedArray(9 * 8 * 4);
  for (let i = 0; i < 72; ++i) {
    data[i * 4 + 1] = green(i % 9);
    data[i * 4 + 3] = 255;
  }
  return data;
}

test("三帧必须来自三个不同时间点且全部成功，纯色画面不判定", async () => {
  const sample = (position) => ({ position, dataUrl: "unused" });
  assert.equal(await compareThumbnailFrames([sample(1), sample(2)]), null);
  assert.equal(await compareThumbnailFrames([sample(1), sample(1), sample(2)]), null);
  const valid = pixels((x) => x * 20);
  assert.equal(compareThumbnailPixels([valid, valid, null]), null);
  assert.equal(compareThumbnailPixels([valid, valid, pixels(() => 0)]), null);
  assert.equal(compareThumbnailPixels([valid, valid, pixels((x) => 224 + x)]), null);
});

test("红通道相同也能辨别方向和亮度变化，轻微噪声不影响结果", () => {
  const a = pixels((x) => 20 * x);
  const b = pixels((x) => 20 * (8 - x));
  const c = pixels((x) => 20 * x + 80);
  const noisy = pixels((x) => 20 * x + (x % 2 ? 4 : 0));
  assert.equal(compareThumbnailPixels([a, a, b]).maxHamming, 64);
  assert.equal(compareThumbnailPixels([a, a, b]).similar, false);
  assert.equal(compareThumbnailPixels([a, a, c]).maxHamming, 0);
  assert.equal(compareThumbnailPixels([a, a, c]).similar, false);
  assert.equal(compareThumbnailPixels([a, a, noisy]).similar, true);
});
