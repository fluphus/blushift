// 运行 node --test app/tests/chapter-ocr-card.test.mjs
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

const edge = join(process.env["ProgramFiles(x86)"] ?? "C:/Program Files (x86)", "Microsoft/Edge/Application/msedge.exe");
const chromium = process.env.CHAPTER_OCR_CHROMIUM ?? process.env.CD_SCOPE_CHROMIUM ??
  [edge, "/usr/bin/chromium", "/usr/bin/google-chrome"].find(existsSync);
const run = promisify(execFile);

test("章节命名卡保持 MKV、来源、播放列表和草稿归属", { skip: !chromium && "需要本地 Chromium" }, async (t) => {
  const temp = await mkdtemp(join(tmpdir(), "blushift-chapter-ocr-"));
  t.after(() => rm(temp, { recursive: true, force: true, maxRetries: 4 }));
  const output = await build({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    plugins: [react()],
    define: { "process.env.NODE_ENV": JSON.stringify("development") },
    logLevel: "error",
    build: {
      write: false,
      minify: false,
      lib: {
        entry: fileURLToPath(new URL("./chapter-ocr-card.fixture.jsx", import.meta.url)),
        name: "ChapterOcrCardTest",
        formats: ["iife"],
      },
    },
  });
  const script = (output.output ?? output[0].output).find((chunk) => chunk.type === "chunk");
  await writeFile(join(temp, "test.js"), script.code);
  const html = join(temp, "test.html");
  await writeFile(html, '<meta charset="utf-8"><main></main><pre id="result">运行中</pre>' +
    '<script>localStorage.setItem("blushift.language", "zh-CN");window.__TAURI_INTERNALS__ = {};</script><script src="test.js"></script>');
  const { stdout } = await run(chromium, [
    "--headless=new", "--disable-background-networking", "--disable-component-update",
    "--disable-sync", "--disable-gpu", "--disable-extensions", "--no-first-run", "--no-sandbox",
    "--host-resolver-rules=MAP * ~NOTFOUND", "--virtual-time-budget=10000", "--dump-dom",
    "--user-data-dir=" + join(temp, "profile"), pathToFileURL(html).href,
  ], { encoding: "utf8", windowsHide: true, timeout: 35_000 });
  assert.match(stdout, /<pre id="result">PASS<\/pre>/, stdout.match(/<pre id="result">[\s\S]*?<\/pre>/)?.[0] ?? stdout);
});
