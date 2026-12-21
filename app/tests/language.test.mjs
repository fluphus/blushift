// Run with node --test app/tests/language.test.mjs. No desktop settings or network are used.
import assert from "node:assert/strict";
import { test } from "node:test";

const key = "blushift.language";
const stored = new Map();
const storage = {
  getItem: (name) => stored.get(name) ?? null,
  setItem: (name, value) => stored.set(name, value),
  removeItem: (name) => stored.delete(name),
};
const win = Object.assign(new EventTarget(), {
  localStorage: storage,
  navigator: { languages: ["fr-CA", "de-DE"] },
});
globalThis.window = win;
globalThis.document = { documentElement: {} };
const { matchLanguages, languageSnapshot, uiLanguage, chooseLanguage, subscribeLanguage } =
  await import("../src/i18n/locale.ts");
const { tr, labels } = await import("../src/i18n/text.ts");
const { installDiagnostic } = await import("../src/lib/deps.ts");
const { describeChapterOcrError } = await import("../src/lib/chapterOcr.ts");
const { missingMkvTools, mkvToolSourceLabel, supportsFlacPackage } = await import("../src/lib/mkvTools.ts");
const { buildChapterCutPlan, resolveSplitOutputs, buildMkvSplitRequest, describeMkvSplitError } =
  await import("../src/lib/mkvSplit.ts");
const { genericStallBannerModel, hkBannerModel } = await import("../src/lib/bdrip.ts");

function storageEvent(name) {
  win.dispatchEvent(Object.assign(new Event("storage"), { key: name }));
}

test("the first supported language wins, with English as the automatic fallback", () => {
  assert.equal(document.documentElement.lang, "en");
  assert.deepEqual(languageSnapshot(), { language: "en", choice: "system" });
  assert.equal(matchLanguages([]), "en");
  assert.equal(matchLanguages(["", "fr", "japanese", "de-DE"]), "en");
  assert.equal(matchLanguages(["zh-Hant-TW", "en-AU"]), "zh-CN");
  assert.equal(matchLanguages(["ja_JP.UTF-8", "zh_CN"]), "ja");
  assert.equal(matchLanguages(["EN-us", "ja"]), "en");
  assert.equal(matchLanguages(["de", "ja-JP", "en"]), "ja");
  assert.equal(matchLanguages([" ZH-Hans "]), "zh-CN");
});

test("storage, the desktop override, and browser preference changes stay in sync", (t) => {
  const seen = [];
  const off = subscribeLanguage(() => seen.push(document.documentElement.lang));
  t.after(() => {
    off();
    delete win.__BLUSHIFT_SYSTEM_LANGUAGE__;
    win.navigator = { languages: ["fr"] };
    chooseLanguage("system");
  });
  win.navigator.languages = ["ja-JP"];
  win.dispatchEvent(new Event("languagechange"));
  assert.equal(uiLanguage(), "ja");
  const previous = languageSnapshot();
  win.dispatchEvent(new Event("languagechange"));
  assert.strictEqual(languageSnapshot(), previous);
  chooseLanguage("zh-CN");
  assert.equal(stored.get(key), "zh-CN");
  win.__BLUSHIFT_SYSTEM_LANGUAGE__ = "en";
  win.dispatchEvent(new Event("languagechange"));
  assert.equal(uiLanguage(), "zh-CN");
  chooseLanguage("system");
  assert.equal(stored.has(key), false);
  assert.equal(uiLanguage(), "en");
  stored.set(key, "ja");
  storageEvent("another-app");
  assert.equal(uiLanguage(), "en");
  storageEvent(key);
  assert.equal(uiLanguage(), "ja");
  stored.set(key, "future-language");
  storageEvent(key);
  assert.equal(languageSnapshot().choice, "system");
  assert.equal(uiLanguage(), "en");
  delete win.__BLUSHIFT_SYSTEM_LANGUAGE__;
  win.navigator = { language: "zh-HK" };
  stored.clear();
  storageEvent(null);
  assert.equal(uiLanguage(), "zh-CN");
  assert.deepEqual(seen, ["ja", "zh-CN", "en", "ja", "en", "zh-CN"]);
  off();
  win.navigator.language = "en";
  win.dispatchEvent(new Event("languagechange"));
  assert.equal(uiLanguage(), "zh-CN");
});

test("manual selection still works when storage is inaccessible", async (t) => {
  Object.defineProperty(win, "localStorage", { configurable: true, get() { throw Error("private"); } });
  t.after(() => {
    Object.defineProperty(win, "localStorage", { configurable: true, value: storage, writable: true });
    chooseLanguage("system");
  });
  const isolated = await import("../src/i18n/locale.ts?private");
  assert.equal(isolated.uiLanguage(), "en");
  isolated.chooseLanguage("ja");
  assert.equal(document.documentElement.lang, "ja");
  isolated.chooseLanguage("system");
  assert.equal(document.documentElement.lang, "en");
});

test("an existing preference is applied on the first frame without a save", async (t) => {
  t.after(() => stored.clear());
  stored.set(key, "ja");
  const isolated = await import("../src/i18n/locale.ts?restored");
  assert.deepEqual(isolated.languageSnapshot(), { language: "ja", choice: "ja" });
  assert.equal(document.documentElement.lang, "ja");
  assert.equal(stored.get(key), "ja");
});

test("only UI copy is localized, placeholders and live labels preserve user content", (t) => {
  t.after(() => chooseLanguage("system"));
  const states = labels({ idle: "无盘", 2: "音乐 CD" });
  const path = "D:/音乐 CD/第1話 $& {1} $1";
  chooseLanguage("en");
  assert.equal(states.idle, "No disc");
  assert.equal(tr("仅停止 {0} 的{1}", path, "无盘"), "Stop only 无盘 on " + path);
  assert.equal(tr(" · {0} 章", 1), " · 1 chapter");
  assert.equal(tr(" · {0} 章", "1"), " · 1 chapter");
  assert.equal(tr(" · {0} 章", 0), " · 0 chapters");
  assert.equal(tr(" · {0} 章", 23), " · 23 chapters");
  assert.equal(tr("toString"), "toString");
  assert.equal(tr("missing {0}", path), "missing " + path);
  chooseLanguage("ja");
  assert.equal(states[2], "音楽 CD");
  assert.equal(tr("仅停止 {0} 的{1}", path, "无盘"), path + " の无盘のみ停止");
  chooseLanguage("zh-CN");
  assert.equal(states.idle, "无盘");
  assert.equal(tr("仅停止 {0} 的{1}", path, "无盘"), "仅停止 " + path + " 的无盘");
});

test("chapter names and cut points reaching mkvmerge are independent of UI labels", (t) => {
  t.after(() => chooseLanguage("system"));
  const totalDurationNs = 60_000_000_000;
  const scan = {
    totalDurationNs,
    chapters: [0, 9_000_000_000, 29_000_000_000].map((startNs, index) => ({ index, startNs })),
    playitems: [],
  };
  const requests = ["en", "ja", "zh-CN"].map((language) => {
    chooseLanguage(language);
    const plan = buildChapterCutPlan(scan, [1, 2]);
    plan[0].episodeTitle = "无盘";
    plan[1].customFileName = "第 1 章 {0}.mkv";
    const outputs = resolveSplitOutputs(plan, { preset: "stem_s01e", stem: "音楽", startEpisode: 5, season: 2 });
    return buildMkvSplitRequest({
      sourceMkv: "/disc/音楽.mkv", outputDir: "/disc/分集", outputs, totalDurationNs,
    });
  });
  assert.deepEqual(requests[0], requests[1]);
  assert.deepEqual(requests[1], requests[2]);
  assert.match(requests[0].segments[0].fileName, /S02E05.*无盘/);
  assert.equal(requests[0].segments[1].fileName, "第 1 章 {0}.mkv");
  assert.deepEqual(requests[0].segments.map((file) => file.ranges), [
    [{ startNs: 0, endNs: 9_000_000_000 }],
    [{ startNs: 9_000_000_000, endNs: 29_000_000_000 }],
    [{ startNs: 29_000_000_000, endNs: null }],
  ]);
});

test("optional MKV tools do not block chapter editing or ordinary splitting", () => {
  const basic = { available: true, mkvmergeAvailable: true };
  const missing = { ...basic, mkvextractAvailable: false, flacAvailable: false };
  for (const purpose of ["chapters", "split", "environment"]) {
    for (const status of [null, basic]) assert.ok(!Object.values(missingMkvTools(status, purpose)).some(Boolean));
  }
  assert.ok(!Object.values(missingMkvTools({ ...missing, mkvmergeAvailable: false }, "chapters")).some(Boolean));
  const helpers = missingMkvTools({ ...missing, available: false }, "split");
  assert.ok(!helpers.needMerge && !helpers.needPropedit && helpers.needFlac && helpers.needExtract);
  assert.ok(missingMkvTools({ ...basic, mkvmergeAvailable: false }, "split").needMerge);
  assert.ok(missingMkvTools({ ...basic, available: false }, "chapters").needPropedit);
  assert.ok(supportsFlacPackage("windows-x86_64"));
  for (const platform of ["linux-x86_64", "macos-aarch64", "windows-aarch64", null]) {
    assert.ok(!supportsFlacPackage(platform));
  }
});

test("MKV split errors follow the UI language and direct WebUI users to the server", (t) => {
  t.after(() => chooseLanguage("system"));
  for (const code of ["MKVTOOLNIX_DAMAGED", "MKVMERGE_NOT_FOUND", "MKVEXTRACT_NOT_FOUND", "FLAC_NOT_FOUND",
    "MKV_SPLIT_AUDIO_FAILED", "MKV_SPLIT_SUBTITLE_FAILED", "MKV_SPLIT_TIMELINE_FAILED",
    "MKV_SPLIT_VERIFY_FAILED", "MKV_SPLIT_UNSUPPORTED_TRACK"]) {
    const raw = `[${code}] raw tool output`;
    const copy = new Set();
    for (const [locale, server] of [["zh-CN", "服务器"], ["ja", "サーバー"], ["en", "server"]]) {
      chooseLanguage(locale);
      const hint = describeMkvSplitError(raw);
      assert.ok(hint && !hint.includes("raw tool output"), code);
      copy.add(hint);
      const web = describeMkvSplitError(raw, true);
      if (!code.startsWith("MKV_SPLIT_")) assert.ok(web.includes(server), code);
      if (code === "MKVTOOLNIX_DAMAGED") {
        assert.equal(describeChapterOcrError(raw, true), web);
        assert.ok(describeChapterOcrError("[MKVPROPEDIT_NOT_FOUND] x", true).includes(server));
        assert.equal(mkvToolSourceLabel("configured_directory", "raw"), tr("指定目录"));
      }
      if (code === "MKVEXTRACT_NOT_FOUND") {
        for (const text of [hint, web]) assert.ok(text.includes("mkvmerge") && text.includes("mkvextract"));
      }
      if (code === "FLAC_NOT_FOUND") assert.ok(web.includes("flac") && web.includes("PATH"));
      if (code === "MKV_SPLIT_UNSUPPORTED_TRACK") assert.doesNotMatch(hint, /FLAC/i);
    }
    assert.equal(copy.size, 3, code);
  }
});

test("stall notices use the event state, preserving the tool output only in diagnostics", (t) => {
  t.after(() => chooseLanguage("system"));
  const event = { attempted: true, stalled: true, guidance: "引擎提示", message: "raw data", silentSeconds: 51 };
  const notices = ["en", "ja", "zh-CN"].map((language) => {
    chooseLanguage(language);
    const hk = hkBannerModel(event);
    assert.equal(hk.kind, "stalled");
    assert.equal(hk.silentSeconds, 51);
    assert.equal(hk.rawMessage, "引擎提示\nraw data");
    const general = genericStallBannerModel({ silentSeconds: 51, hkFailTimeoutSeconds: 120 });
    assert.match(general.title, /51/);
    assert.match(general.autoKillNote, /120/);
    const manual = genericStallBannerModel({ silentSeconds: null, hkFailTimeoutSeconds: 0 });
    assert.doesNotMatch(manual.title, /null|undefined/);
    assert.notEqual(manual.autoKillNote, general.autoKillNote);
    assert.doesNotMatch(hk.message + general.message, /引擎提示|raw data/);
    return [hk.message, general.message];
  });
  for (const column of [0, 1]) assert.equal(new Set(notices.map((row) => row[column])).size, 3);
});

test("only a typed offline mismatch can offer a checksum confirmation", () => {
  const hash = "ab".repeat(32);
  const path = "D:/本地/a.zip";
  const message = "SHA256 校验失败，实际 " + hash + "（错误类型：checksum_mismatch）";
  const failure = { message: "any locale", errorKind: "checksum_mismatch", actualSha256: hash };
  assert.deepEqual(installDiagnostic(message, "mpv", path), { errorKind: null });
  assert.deepEqual(installDiagnostic({ message }, "mpv", path), { errorKind: null });
  assert.deepEqual(installDiagnostic(failure, "mpv", " " + path + " "), {
    errorKind: "checksum_mismatch", offline: { path, sha256: hash },
  });
  for (const component of ["redumper", "mkvtoolnix"]) {
    assert.deepEqual(installDiagnostic(failure, component, path), { errorKind: "checksum_mismatch" });
  }
  for (const noFile of [" ", null, undefined]) {
    assert.equal(installDiagnostic(failure, "mpv", noFile).offline, undefined);
  }
  for (const invalid of [null, 1, hash.slice(1), hash + "a", hash.toUpperCase(), "z".repeat(64)]) {
    assert.equal(installDiagnostic({ ...failure, actualSha256: invalid }, "mpv", path).offline, undefined);
  }
  for (const kind of ["unknown", "toString", "local_io", "archive_unsafe", null]) {
    assert.equal(installDiagnostic({ ...failure, errorKind: kind, message }, "mpv", path).offline, undefined);
  }
});
