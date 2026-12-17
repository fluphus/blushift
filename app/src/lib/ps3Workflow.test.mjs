import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as react from "react";
import * as jsx from "react/jsx-runtime";
import { renderToStaticMarkup } from "react-dom/server";
import ts from "typescript";
import * as text from "../i18n/text.ts";
import { chooseLanguage } from "../i18n/locale.ts";
import * as format from "./format.ts";
import * as optical from "./opticalMedia.ts";
const { MEDIA_MODES, mediaModeFor, detectedPlayStation, preferredDrive, videoDiscName } = optical;

function load(file, modules, extra = "") {
  const source = readFileSync(new URL(file, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source + extra, {
    fileName: file,
    compilerOptions: {
      target: ts.ScriptTarget.ES2020,
      module: ts.ModuleKind.CommonJS,
      jsx: ts.JsxEmit.ReactJSX,
    },
  });
  const exports = {};
  modules = { "../i18n/text.ts": text, ...modules };
  new Function("require", "exports", outputText)((id) => modules[id] ?? {}, exports);
  return exports;
}

const { EMPTY_WORKFLOW, formFromSettings, settingsFromForm, workflowRequest, WorkflowReport, platformError, capabilityNote, PlatformSupportCard, EMPTY_DISC, discRequest, approveDisc, DiscResult } = load(
  "../components/PlatformSupportCard.tsx",
  {
    react, "react/jsx-runtime": jsx, "../lib/format": format,
    "../lib/hostCapabilities": { useHostCapabilities: () => ({ isWebUi: true, host: "webui" }) },
  },
  "\nexport { EMPTY_WORKFLOW, formFromSettings, settingsFromForm, workflowRequest, WorkflowReport, platformError, capabilityNote, EMPTY_DISC, discRequest, approveDisc, DiscResult };",
);
const locked = { rawOnly: true, externalToolsEnabled: false };
const enabled = { rawOnly: false, externalToolsEnabled: false };
const disc = { ...EMPTY_WORKFLOW, drive: "F:", outputDir: "D:\\backups\\new" };
const directory = { ...disc, source: "directory", sourcePath: "/game" };

const desktop = load("../components/PlatformSupportCard.tsx", {
  react, "react/jsx-runtime": jsx, "../lib/format": format,
  "../lib/hostCapabilities": { useHostCapabilities: () => ({ isWebUi: false, host: "desktop_gui" }) },
  "./Toast": { useToast: () => ({}) },
  "./SegmentedControl": load("../components/SegmentedControl.tsx", { react, "react/jsx-runtime": jsx }),
});
function renderPlatform(platform = null, drive = "") {
  return renderToStaticMarkup(react.createElement(desktop.PlatformSupportCard, {
    platform, drive, revision: 1, onActivity: () => {},
  }));
}

test("only validated PS data discs auto-select PlayStation, with manual and active tasks taking priority", () => {
  assert.deepEqual(MEDIA_MODES.map(({ label }) => label), ["影碟", "音乐 CD", "PlayStation"]);
  for (const playStation of ["ps1", "ps2", "ps3"]) {
    const data = { kind: "data", playStation };
    assert.equal(detectedPlayStation(data), playStation);
    assert.equal(mediaModeFor(data), "ps");
    assert.equal(mediaModeFor(data, "video"), "video");
    assert.equal(mediaModeFor(data, undefined, "cdRip"), "cd");
    assert.equal(mediaModeFor(data, undefined, "backup"), "video");
  }
  for (const data of [null, undefined, { kind: "data", label: "PS3_GAME", detail: "CDFS" },
    { kind: "data", playStation: null }, { kind: "data", playStation: "ps4" },
    { kind: "bluRay", playStation: "ps3" }, { kind: "unknown", playStation: "ps1" }]) {
    assert.equal(detectedPlayStation(data), null);
    assert.equal(mediaModeFor(data), data?.kind === "bluRay" ? "video" : undefined);
    assert.equal(mediaModeFor(data, "ps", "bdRip"), "ps");
  }
  assert.equal(mediaModeFor({ kind: "audioCd", playStation: "ps3" }), "cd");
});

test("only a recognized video disc goes straight to movie actions", () => {
  for (const kind of ["dvd", "bluRay", "uhdBluRay"]) {
    const media = { kind, label: "PS3_GAME" };
    assert.equal(mediaModeFor(media), "video");
    assert.match(videoDiscName(media), /影碟/);
    assert.doesNotMatch(videoDiscName(media), /PS3_GAME/);
  }
  for (const kind of ["blankMedia", "unknown", "data", "future"]) {
    assert.equal(mediaModeFor({ kind, label: "BDMV" }), undefined);
    assert.equal(mediaModeFor({ kind }, "cd"), "cd");
    assert.equal(mediaModeFor({ kind }, undefined, "bdRip"), "video");
  }
});

test("drive enumeration respects an explicit choice even without a readable volume", () => {
  const drives = [{ drive: "F", ready: false, label: null }, { drive: "G", ready: true, label: "AUDIO" }];
  assert.equal(preferredDrive(drives, "F"), "F");
  assert.equal(preferredDrive(drives, "F", true), "G");
  const unmounted = { ...drives[0], mediaPresent: true };
  assert.equal(preferredDrive([unmounted, drives[1]], "F", true), "F");
  assert.equal(preferredDrive([unmounted, drives[1]], "G", true), "G");
  assert.equal(optical.hasMedia(unmounted), true);
  assert.equal(optical.hasMedia({ ...drives[0], label: "DISC" }), false);
  assert.equal(preferredDrive(drives, null), "G");
  assert.equal(preferredDrive(drives, "H"), "G");
  assert.equal(preferredDrive([drives[0]], "G"), "F");
  assert.equal(preferredDrive([], "F"), null);
});

const startComponents = load("../components/MediaStart.tsx", { "react/jsx-runtime": jsx });

test("the drive home shows automatic status before offering a manual choice", () => {
  const { DiscStart } = load("../components/DiscStart.tsx", {
    "react/jsx-runtime": jsx, "./MediaStart": startComponents, "../lib/opticalMedia": optical,
  });
  const renderStart = (props) => renderToStaticMarkup(react.createElement(DiscStart, {
    connected: true, searching: false, hasDisc: false, probing: false, disc: null, error: null, ...props,
  }));
  const idle = renderStart({});
  assert.match(idle, /请放入光盘/);
  assert.match(idle, /影碟.*音乐 CD.*PlayStation/);
  assert.doesNotMatch(idle, /<button|手动选择/);
  assert.match(renderStart({ hasDisc: true }), /检测到光盘.*识别光盘/);
  assert.doesNotMatch(renderStart({ probing: true }), /<button/);
  const disconnected = renderStart({ connected: false });
  assert.match(disconnected, /未找到光驱.*刷新光驱.*打开本地文件/);
  assert.doesNotMatch(disconnected, /手动选择/);
  assert.doesNotMatch(renderStart({ disc: { kind: "blankMedia" } }), /<button|手动选择/);
  assert.match(renderStart({ disc: { kind: "blankMedia" } }), /空白光盘/);
  const unknown = renderStart({ disc: { kind: "unknown", label: "BAD_TITLE", detail: "test detail" } });
  assert.match(unknown, /未能识别光盘类型.*重新识别光盘.*<details>.*test detail/);
  assert.doesNotMatch(unknown, /BAD_TITLE|播放影碟|保存视频/);
  assert.match(unknown, /手动选择.*影碟.*音乐 CD.*PlayStation/);
  assert.doesNotMatch(renderStart({ blocked: "正在备份" }), />识别光盘</);
});

test("drive labels use matching evidence and never infer a platform from the manual workspace", () => {
  const { DriveButton } = load("../components/DriveButton.tsx", {
    "react/jsx-runtime": jsx, "../lib/format": format, "../lib/opticalMedia": optical, "./MediaStart": startComponents,
  });
  const renderDrive = (media, activity, drive = { drive: "F", label: "DISC", ready: true }, navigation = false) => renderToStaticMarkup(react.createElement(DriveButton, {
    drive, selected: true, media, activity, probing: false, navigation,
  }));
  const media = { driveLetter: "F", label: "GAME", kind: "data", playStation: "ps2" };
  assert.match(renderDrive(media), /F:.*GAME.*PS2/);
  assert.match(renderDrive({ ...media, driveLetter: "G" }), /DISC.*待识别/);
  assert.doesNotMatch(renderDrive(undefined), /PS[123]|PlayStation/);
  assert.match(renderDrive(media, { kindLabel: "备份", percent: 42 }), /备份 42%/);
  const noVolume = { drive: "sr0", label: null, ready: false };
  const audio = renderDrive({ driveLetter: "sr0", kind: "audioCd" }, undefined, noVolume);
  assert.match(audio, /\/dev\/sr0.*Audio CD/);
  assert.doesNotMatch(audio, /等待放盘|未读取到卷标/);
  assert.doesNotMatch(renderDrive(null, undefined, noVolume), /等待放盘|空托盘/);
  const entry = renderDrive({ driveLetter: "sr0", kind: "audioCd" }, undefined, noVolume, true);
  assert.match(entry, /aria-current="page".*title="\/dev\/sr0.*class="bs-nav-text">sr0<.*音乐 CD/);
  assert.match(renderDrive(media, undefined, undefined, true), /class="bs-nav-text">F:<.*PS2/);
  assert.doesNotMatch(renderDrive({ ...media, driveLetter: "G" }, undefined, undefined, true), /PS2/);
});

test("desktop follows the selected device and starts on the recognized platform", () => {
  for (const platform of ["ps1", "ps2", "ps3"]) {
    const html = renderPlatform(platform, "F");
    const section = platform === "ps3" ? "PS3" : "PS1 / PS2";
    const tabs = html.match(/<div[^>]*aria-label="光盘类型"[^>]*>(.*?)<\/div>/s)?.[1] ?? "";
    const selected = [...tabs.matchAll(/<button[^>]*aria-pressed="true"[^>]*>(.*?)<\/button>/gs)];
    assert.deepEqual(selected.map((match) => match[1].replace(/<[^>]+>/g, "")), [section]);
    assert.doesNotMatch(html, /id="(?:ps-disc|ps3-workflow)-drive"/);
    assert.match(html, /备份 PlayStation 光盘/);
    if (platform !== "ps3") assert.ok(html.includes('value="' + platform + '" selected=""'));
    assert.doesNotMatch(html, /class="card\b/);
  }
  assert.doesNotMatch(renderPlatform("ps2", "sr0"), /id="(?:ps-disc|ps3-workflow)-drive"/);
  assert.match(renderPlatform(), /id="ps3-workflow-drive"/);
  assert.doesNotMatch(renderPlatform(), /id="ps-disc-drive"[^>]*readOnly/);
});

test("desktop offers the three PS3 backup actions and separate PS1/PS2 image and drive controls", () => {
  const html = renderPlatform();
  const actions = html.split('aria-label="PS3 光盘备份"')[1].match(/<select\b[^>]*>(.*?)<\/select>/s)[1];
  assert.deepEqual([...actions.matchAll(/<option value="([^"]+)"/g)].map((match) => match[1]), ["raw", "decrypt", "export"]);
  for (const field of ["ps-disc-sourcePath", "ps-disc-drive", "ps-disc-redumperPath", "从光驱读取 TITLE_ID"]) {
    assert.ok(html.includes(field));
  }
});

test("platform settings keep both switches and directories while dropping obsolete program paths", () => {
  const settings = { ...locked, keyDir: "/keys", ps3OutputRoot: "/backups" };
  const obsolete = { ps3decPath: "missing", rpcs3Path: "relative" };
  const form = formFromSettings({ ...settings, ...obsolete });
  assert.deepEqual(form, settings);
  assert.deepEqual(settingsFromForm({ ...form, ...obsolete }), settings);
  assert.deepEqual(settingsFromForm({ ...form, keyDir: " ", ps3OutputRoot: "  /new  ", externalToolsEnabled: true }),
    { ...locked, keyDir: null, ps3OutputRoot: "/new", externalToolsEnabled: true });
  assert.deepEqual(settingsFromForm(formFromSettings({ ...enabled, keyDir: null, ps3OutputRoot: null })),
    { ...enabled, keyDir: null, ps3OutputRoot: null });
});

test("local PS3 tools distinguish an existing ISO folder from a new export folder in all languages", () => {
  try {
    for (const [locale, existing, empty, builtIn] of [
      ["zh-CN", "已有文件夹", "空文件夹", "内置密钥库"],
      ["en", "existing folder", "empty folder", "built-in database"],
      ["ja", "既存のフォルダー", "空のフォルダー", "内蔵"],
    ]) {
      chooseLanguage(locale);
      const html = renderToStaticMarkup(react.createElement(desktop.PlatformSupportCard, {
        drive: "", platform: null, revision: 1, onReturnToLocal() {}, onActivity() {},
      }));
      for (const s of [existing, empty, builtIn, ".dec.iso", "exported"]) assert.ok(html.includes(s), s);
      assert.doesNotMatch(html, /D:\\Rips|undefined/);
      const output = platformError("[PS3_DECRYPT_DIRECTORY] details");
      assert.equal(output.message, "[PS3_DECRYPT_DIRECTORY]");
      assert.ok(platformError("[PS3_EXPORT_INVALID_INPUT] details").title.includes(empty));
      if (locale === "en") assert.doesNotMatch(output.title, /\p{Script=Han}/u);
      if (locale === "ja") assert.match(output.title, /[ぁ-ん]/);
    }
  } finally { chooseLanguage("system"); }
});

test("PS3 backup, built-in decryption and export requests are independent of external tool access", () => {
  const settings = { ...enabled, keyDir: "/keys" };
  for (const action of ["raw", "decrypt", "export"]) {
    const form = { ...disc, action, searchKeyDir: true, decryptBeforeExport: action === "export" };
    const request = workflowRequest(form, settings, false);
    assert.deepEqual(request, {
      action, drive: "F", outputDir: disc.outputDir, confirmOwnedDisc: true,
      ...(action !== "raw" && { dkeyDir: "/keys", allowDecrypt: true }),
      ...(action === "export" && { decryptBeforeExport: true }),
    });
    assert.deepEqual(workflowRequest(form,
      { ...settings, externalToolsEnabled: true }, false), request);
  }
});

test("accept one explicit drive and optional positive wait; never infer a device", () => {
  for (const drive of ["", "*", "all", "F,G", "F: G:", "sr36"]) {
    assert.equal(typeof workflowRequest({ ...disc, drive }, locked, true), "string");
  }
  for (const wait of ["0", "-3", "1.2", "1e4", "not a number"]) {
    assert.equal(typeof workflowRequest({ ...disc, wait }, locked, false), "string");
  }
  assert.deepEqual(workflowRequest({ ...disc, drive: "/dev/sr0", wait: "15" }, locked, true), {
    action: "raw", outputDir: disc.outputDir, drive: "sr0", waitForDiscSeconds: 15,
  });
  assert.deepEqual(workflowRequest({ ...disc, dkeyPath: "/hidden", useRedump: true }, locked, false), {
    action: "raw", outputDir: disc.outputDir, drive: "F", confirmOwnedDisc: true,
  });
  assert.equal(typeof workflowRequest({ ...disc, outputDir: "relative" }, locked, true), "string");
  assert.equal(typeof workflowRequest({ ...disc, action: "unknown" }, enabled, true), "string");
  assert.equal(typeof workflowRequest({ ...directory, action: "raw" }, enabled, false), "string");
});

test("only send selected source and action fields; raw-only blocks every decryption", () => {
  const file = { ...disc, source: "iso", sourcePath: "/disc.iso", wait: "12", action: "decrypt" };
  assert.deepEqual(workflowRequest(file, enabled, false), {
    action: "decrypt", sourcePath: file.sourcePath, outputDir: file.outputDir,
    confirmOwnedDisc: true, allowDecrypt: true,
  });
  assert.match(workflowRequest(file, locked, false), /仅允许原盘备份/);
  assert.match(workflowRequest({ ...file, dkeyPath: "relative.dkey" }, enabled, false), /dkey 文件的完整路径/);
  assert.equal(typeof workflowRequest({ ...directory, action: "decrypt" }, enabled, true), "string");
  for (const action of ["decrypt", "export"]) {
    const keyed = { ...file, action, dkeyPath: "/local.dkey", decryptBeforeExport: action === "export" };
    assert.match(workflowRequest(keyed, locked, false), /仅允许原盘备份/);
    assert.deepEqual(workflowRequest(keyed, enabled, false), {
      action, sourcePath: file.sourcePath, outputDir: file.outputDir, confirmOwnedDisc: true,
      allowDecrypt: true, dkeyPath: "/local.dkey",
      ...(action === "export" && { decryptBeforeExport: true }),
    });
  }
  assert.deepEqual(workflowRequest({ ...directory, action: "export" }, locked, false), {
    action: "export", sourcePath: "/game", outputDir: disc.outputDir, confirmOwnedDisc: true,
  });
});

test("offline matching needs no path, and plain exports ignore hidden key options", () => {
  const input = { ...disc, action: "export", decryptBeforeExport: true };
  const plain = { action: "export", drive: "F", outputDir: disc.outputDir };
  assert.deepEqual(workflowRequest({ ...input, decryptBeforeExport: false, dkeyPath: "/hidden", useRedump: true }, locked, true), plain);
  assert.deepEqual(workflowRequest(input, enabled, true), { ...plain, decryptBeforeExport: true });
  assert.deepEqual(workflowRequest(input, enabled, false), {
    ...plain, decryptBeforeExport: true, confirmOwnedDisc: true, allowDecrypt: true,
  });
  assert.match(workflowRequest(input, locked, false), /仅允许原盘备份/);
  assert.deepEqual(workflowRequest({ ...input, source: "directory", sourcePath: "/game" }, locked, true),
    { action: "export", sourcePath: "/game", outputDir: disc.outputDir });
});

test("additional key sources are opt-in and excluded from raw and directory requests", () => {
  const settings = { ...enabled, keyDir: "/keys" };
  const automatic = { ...disc, action: "decrypt", searchKeyDir: true, useRedump: true };
  assert.match(workflowRequest(automatic, enabled, true), /密钥目录/);
  assert.match(workflowRequest(automatic, { ...settings, rawOnly: true }, false), /仅允许原盘备份/);
  assert.match(workflowRequest({ ...automatic, dkeyPath: "/file" }, settings, true), /不能同时/);
  const plan = { action: "decrypt", drive: "F", outputDir: disc.outputDir, dkeyDir: "/keys", useRedump: true };
  assert.deepEqual(workflowRequest(automatic, settings, true), plan);
  assert.deepEqual(workflowRequest(automatic, settings, false), { ...plan, confirmOwnedDisc: true, allowDecrypt: true });
  assert.equal(workflowRequest({ ...automatic, useRedump: false }, settings, true).useRedump, undefined);
  assert.equal(workflowRequest({ ...automatic, searchKeyDir: false }, enabled, true).dkeyDir, undefined);
  for (const input of [{ ...automatic, action: "raw" }, { ...automatic, action: "export", source: "directory", sourcePath: "/game" }]) {
    const request = workflowRequest(input, settings, false);
    assert.equal(typeof request, "object");
    for (const key of ["useRedump", "dkeyDir", "allowDecrypt"]) assert.ok(!(key in request));
  }
});

test("bundled key matching, offline previews and network consent read correctly in each language", () => {
  const render = (details) => renderToStaticMarkup(react.createElement(WorkflowReport, { report: {
    action: "decrypt", stages: ["probe", "keyLookup", "decrypt"], outputDir: "/out", ...details,
  }}));
  try {
    for (const [locale, label, offline] of [["zh-CN", "内置密钥库", "未读取密钥"], ["en", "Built-in key database", "did not read any keys"], ["ja", "内蔵キーデータベース", "キーを読み取っていません"]]) {
      chooseLanguage(locale);
      const result = render({ keySource: "bundled", useRedump: true, dryRun: false });
      assert.ok(result.includes(label));
      assert.doesNotMatch(result, /Redump|HTTP|undefined/);
      assert.ok(render({ dryRun: true }).includes(offline));
      assert.match(render({ dryRun: true, useRedump: true }), /HTTP/);
      const missing = platformError("[PS3_KEY_NOT_FOUND] details");
      assert.match(missing.title, /dkey/);
      assert.equal(missing.message, "[PS3_KEY_NOT_FOUND]");
      assert.match(platformError("[PS3_KEY_NETWORK] details").title, /Redump/);
      assert.match(platformError("[PS3_KEY_LIMIT] details").title, /dkey/);
      assert.match(platformError("[PS3_KEY_ARCHIVE] details").title, /8 MiB/);
      assert.ok(platformError("[PS3_DECRYPT_DISABLED] details").title.includes(text.tr("仅允许原盘备份")));
      for (const detail of ["[PS3_KEY_PROBE] details", "[PS3_DKEY_INVALID] 7 bytes", "[OTHER] failed", "unstructured"]) {
        assert.equal(platformError(detail).message, detail);
      }
    }
  } finally { chooseLanguage("system"); }
});

test("capability hints use platform and action IDs across language changes", () => {
  try {
    for (const locale of ["en", "ja", "zh-CN"]) {
      chooseLanguage(locale);
      const hint = (platform, action) => capabilityNote(platform, action, "fallback");
      assert.match(hint("ps3", "decrypt"), /dkey/);
      assert.ok(hint("ps3", "decrypt").includes(text.tr("仅允许原盘备份")));
      assert.doesNotMatch(hint("ps1", "rawDump"), /DVD/);
      assert.match(hint("ps2", "rawDump"), /DVD/);
      assert.equal(hint("unknown", "rawDump"), "fallback");
      for (const platform of ["ps1", "ps2", "ps3", "saturn", "xbox"]) {
        for (const action of ["probe", "metadata", "rawDump", "decrypt", "export"]) {
          const note = hint(platform, action);
          assert.doesNotMatch(note, /fallback|P0|MVP/);
          if (locale === "en") assert.doesNotMatch(note, /\p{Script=Han}/u);
          if (locale === "ja") assert.match(note, /[ぁ-ん]/);
        }
      }
    }
  } finally { chooseLanguage("system"); }
});

test("PS3 backup report shows verification data and the selected key source", () => {
  const report = {
    dryRun: false, action: "export", outputDir: "/backup", titleId: "BCES01584",
    stages: ["probe", "raw", "keyLookup", "decrypt", "export"], keySource: "local",
    raw: { sizeBytes: 1234, sha256: "c".repeat(64) }, decrypted: { outputPath: "/backup/decrypted.iso" },
    exported: { files: 2, manifestPath: "/backup/game/ps3-export-manifest.json" },
  };
  const html = renderToStaticMarkup(react.createElement(WorkflowReport, { report }));
  for (const text of ["任务完成", "BCES01584", report.raw.sha256, "本地自动匹配", report.decrypted.outputPath, report.exported.manifestPath]) {
    assert.ok(html.includes(text));
  }
});

function discPreview(request, redumper) {
  return {
    dryRun: true, action: request.action, drive: request.drive, outputDir: request.outputDir,
    expectedTitleId: request.expectedTitleId ?? null, expectedPlatform: request.expectedPlatform ?? null,
    waitForDiscSeconds: request.waitForDiscSeconds ?? null, redumper, image: null, backupFiles: [],
  };
}

test("PS1/PS2 plans discard stale fields and require explicit tool approval", () => {
  const form = {
    ...EMPTY_DISC, drive: "F:", wait: "15", sourcePath: "/rips/disc.cue", outputDir: "/rips/new",
    redumperPath: "/tools/redumper", expectedTitleId: "slus-12345", expectedPlatform: "ps1",
  };
  const capture = { action: "raw", drive: "F", waitForDiscSeconds: 15, outputDir: form.outputDir,
    redumperPath: form.redumperPath, expectedTitleId: "SLUS-12345", expectedPlatform: "ps1" };
  assert.deepEqual(discRequest(form), capture);
  for (const change of [{ drive: "all" }, { wait: "86401" }, { expectedTitleId: "SLUS_123.45" },
    { outputDir: "relative" }, { redumperPath: "relative" }, { drive: "" }]) {
    assert.equal(typeof discRequest({ ...form, ...change }), "string");
  }
  const redumper = { path: form.redumperPath, managed: false, ready: true, sha256: "1".repeat(64) };
  const report = discPreview(capture, redumper);
  assert.deepEqual(approveDisc(capture, report), {
    ...capture, confirmOwnedDisc: true, approvedRedumperSha256: redumper.sha256,
  });
  for (const change of [{ path: "/other" }, { managed: true }, { ready: false }, { sha256: "bad" }]) {
    assert.match(approveDisc(capture, { ...report, redumper: { ...redumper, ...change } }), /预演/);
  }
  for (const change of [{ dryRun: false }, { redumper: null }, { drive: "G" }, { waitForDiscSeconds: 10 },
    { outputDir: "/other" }, { expectedTitleId: null }, { expectedPlatform: "ps2" }]) {
    assert.match(approveDisc(capture, { ...report, ...change }), /预演/);
  }
});

test("PS1/PS2 only authorize downloads for a missing managed redumper", () => {
  const raw = discRequest({ ...EMPTY_DISC, drive: "/dev/sr0", outputDir: "/out", redumperPath: " " });
  assert.deepEqual(raw, { action: "raw", outputDir: "/out", drive: "sr0" });
  const redumper = { name: "redumper", path: "/deps/redumper", managed: true, ready: false, sha256: "a".repeat(64) };
  const report = discPreview(raw, redumper);
  const approved = { ...raw, confirmOwnedDisc: true, approvedRedumperSha256: redumper.sha256 };
  assert.deepEqual(approveDisc(raw, report), { ...approved, allowDownloads: true });
  assert.deepEqual(approveDisc(raw, discPreview(raw, { ...redumper, ready: true })), approved);
  assert.match(approveDisc(raw, discPreview(raw, { ...redumper, managed: false, ready: true })), /预演/);
  assert.match(approveDisc(raw, discPreview(raw, { ...redumper, ready: undefined })), /预演/);
  const html = renderToStaticMarkup(react.createElement(DiscResult, { image: null, report }));
  for (const text of ["待下载", "b780", redumper.sha256]) assert.ok(html.includes(text));
});

test("PS1/PS2 distinguish read-only image identification, drive preview and verified files", () => {
  const report = discPreview({ action: "raw", drive: "F", outputDir: "/rips/new" }, {
    name: "redumper", path: "/tools/redumper", managed: false, ready: true, sha256: "3".repeat(64),
  });
  const render = (image, data) => renderToStaticMarkup(react.createElement(DiscResult, { image, report: data }));
  const preview = render(null, report);
  for (const message of ["预演不访问光驱", "自备", report.redumper.sha256]) assert.ok(preview.includes(message));
  assert.doesNotMatch(preview, /任务完成/);
  const image = { platform: "ps1", titleId: "SLUS-12345", bootPath: "SLUS_123.45", trackCount: 2, sectorSize: 2352 };
  const probe = render(image, null);
  assert.match(probe, /SLUS-12345/);
  assert.doesNotMatch(probe, /任务完成|预演|redumper/);
  const file = { path: "disc.cue", sha256: "4".repeat(64), bytes: 302 };
  const completed = render(image, { ...report, dryRun: false, backupFiles: [file] });
  for (const message of ["PS1", "SLUS-12345", "2 轨", "disc.cue", file.sha256]) assert.ok(completed.includes(message));
});

test("WebUI omits the desktop card; desktop IPC preserves the task ID and dryRun flag", async () => {
  assert.doesNotMatch(renderToStaticMarkup(react.createElement(PlatformSupportCard)), /<(input|button|select)\b/);
  const ipc = load("./ipc.ts", {
    "./format": format, "@tauri-apps/api/core": { invoke: async (...args) => args },
  });
  const settings = { ...enabled, keyDir: "/keys", ps3OutputRoot: "/backups" };
  assert.deepEqual(await ipc.platformSupportConfigSet(settingsFromForm(formFromSettings(settings))), [
    "platform_support_config_set", { settings },
  ]);
  const decrypt = {
    taskId: "decrypt", inputPath: "/raw.iso", keyPath: "/file.dkey",
    outputDir: "/decrypted", confirmOwnedDisc: true,
  };
  assert.deepEqual(await ipc.ps3DecryptIso(decrypt), ["ps3_decrypt_iso", decrypt]);
  const offline = { ...decrypt, keyPath: "" };
  assert.deepEqual(await ipc.ps3DecryptIso(offline), ["ps3_decrypt_iso", offline]);
  const exportGame = {
    taskId: "export", sourcePath: "/decrypted/raw.dec.iso", outputDir: "/game", confirmOwnedDisc: true,
  };
  assert.deepEqual(await ipc.ps3ExportGame(exportGame), ["ps3_export_game", exportGame]);
  const request = workflowRequest(disc, locked, true);
  assert.deepEqual(await ipc.ps3WorkflowRun("task", request, true), [
    "ps3_workflow_run", { taskId: "task", request, dryRun: true },
  ]);
  assert.deepEqual(await ipc.ps3TaskCancel("task"), ["ps3_task_cancel", { taskId: "task" }]);
  assert.deepEqual(await ipc.ps3ProbeDrive("F"), ["ps3_probe_drive", { drive: "F" }]);
  const plan = { action: "raw", drive: "F", outputDir: "/rips/new", redumperPath: "/tools/redumper" };
  assert.deepEqual(await ipc.psDiscProbe("/rips/disc.iso"), ["ps_disc_probe", { path: "/rips/disc.iso" }]);
  assert.deepEqual(await ipc.psDiscWorkflowRun("ps-plan", plan, true), [
    "ps_disc_workflow_run", { taskId: "ps-plan", request: plan, dryRun: true },
  ]);
});
