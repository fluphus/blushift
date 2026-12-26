// 运行：node --test app/tests/cd-disc-scope.test.mjs
// 可用 CD_SCOPE_CHROMIUM 指定 Chromium、Chrome 或 Edge 的可执行文件。
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";
import react from "@vitejs/plugin-react";
import { build } from "vite";

const run = promisify(execFile);
const edge = join(process.env["ProgramFiles(x86)"] ?? "C:/Program Files (x86)", "Microsoft/Edge/Application/msedge.exe");
const chromium = process.env.CD_SCOPE_CHROMIUM ??
  [edge, "/usr/bin/chromium", "/usr/bin/google-chrome"].find(existsSync);

const options = { skip: !chromium && "需要本地 Chromium" };
test("CD 异步操作保持光驱和探测归属", options, (t) =>
  runFixture(t, "cd-disc-scope", "window.__BLUSHIFT_WEBUI__ = true;"));
test("桌面启动只识别空闲且有盘的光驱，忽略迟到的结果", options, (t) =>
  runFixture(t, "optical-startup", "window.isTauri = true; window.__TAURI_INTERNALS__ = {};"));

test("CD 校准、六阶段进度与设备刷新保持单盘归属", options, (t) =>
  runFixture(t, "cd-flow", "window.isTauri = true; window.__TAURI_INTERNALS__ = {};"));

test("左下角抓取速度跨页常驻，双驱独立测速、跳转和停止", options, (t) =>
  runFixture(t, "rip-sidebar", "window.isTauri = true; window.__TAURI_INTERNALS__ = {};"));

test("两集动画 BD 从选片、保存到分集 NFO 和 MKVToolNix 安装、目录复用", options, (t) =>
  runFixture(t, "episode-matching", "window.isTauri = true; window.__TAURI_INTERNALS__ = {};"));

test("退盘后恢复分集、校对并拆分已有 MKV，WebUI 保持只读权限", options, (t) =>
  runFixture(t, "capture-history", "window.isTauri = true; window.__TAURI_INTERNALS__ = {};"));

for (const web of [false, true]) {
  test(`${web ? "WebUI" : "桌面"} MKV 分割按需处理 FLAC 工具、进度和实际重建轨数`, options, (t) =>
    runFixture(t, "mkv-split", `window.__TAURI_INTERNALS__ = {}; window.__BLUSHIFT_WEBUI__ = ${web};`));
  test(`${web ? "WebUI" : "桌面"} MKV 手动切点、无章时间轴与 TrueHD 起音`, options, (t) =>
    runFixture(t, "mkv-manual-cuts", `window.__TAURI_INTERNALS__ = {}; window.__BLUSHIFT_WEBUI__ = ${web};`));
}

async function runFixture(t, name, init) {
  const temp = await mkdtemp(join(tmpdir(), "blushift-optical-"));
  t.after(() => rm(temp, { recursive: true, force: true, maxRetries: 4 }));
  const entry = fileURLToPath(new URL("./" + name + ".fixture.jsx", import.meta.url));
  const output = await build({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    plugins: [react()],
    define: { "process.env.NODE_ENV": JSON.stringify("development") },
    logLevel: "error",
    build: { write: false, minify: false, lib: { entry, name: "OpticalFixture", formats: ["iife"] } },
  });
  const chunks = output.output ?? output[0].output;
  const script = chunks.find((chunk) => chunk.type === "chunk");
  await writeFile(join(temp, "test.js"), script.code);
  const css = chunks.filter((chunk) => chunk.type === "asset" && chunk.fileName.endsWith(".css"));
  await writeFile(join(temp, "test.css"), css.map((chunk) => chunk.source).join("\n"));
  const html = join(temp, "test.html");
  await writeFile(html, '<!doctype html><meta charset="utf-8"><link rel="stylesheet" href="test.css"><main></main><pre id="result">运行中</pre>' +
    '<script>localStorage.setItem("blushift.language", "zh-CN");' + init + '</script><script src="test.js"></script>');
  const { stdout } = await run(chromium, [
    "--headless=new",
    "--window-size=960,600",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-sync",
    "--disable-gpu",
    "--disable-extensions",
    "--host-resolver-rules=MAP * ~NOTFOUND",
    "--no-first-run",
    "--no-sandbox",
    "--virtual-time-budget=10000",
    "--dump-dom",
    "--user-data-dir=" + join(temp, "profile"),
    pathToFileURL(html).href,
  ], { encoding: "utf8", windowsHide: true, timeout: 35_000 });
  assert.match(stdout, /<pre id="result">PASS<\/pre>/, stdout.match(/<pre id="result">[\s\S]*?<\/pre>/)?.[0] ?? stdout);
}
