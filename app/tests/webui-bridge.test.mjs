import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../../crates/blushift-engine/src/webui/bridge.rs", import.meta.url), "utf8");
const [, script] = source.match(/const BRIDGE_JS: &str = r##"([\s\S]*?)"##;/);
const key = "blushift.webui.token";
const example = "ab".repeat(16);

// Run the exact inline bridge, with no browser profile, real storage or network.
function bridge(lang, { signedIn = false, disabledStorage = false } = {}) {
  const nodes = new Map();
  function element(tag) {
    const el = {
      tag, value: "", children: [], events: {}, attrs: {},
      setAttribute(k, v) { this.attrs[k] = v; },
      addEventListener(k, handler) { this.events[k] = handler; },
      appendChild(child) { this.children.push(child); },
      focus() { this.focused = true; },
      select() { this.selected = true; },
    };
    nodes.set(tag, el);
    return el;
  }
  const root = element("main");
  const document = {
    documentElement: { lang, dataset: { theme: "dark" } },
    body: element("body"), head: element("head"), readyState: "complete",
    getElementById: id => id === "root" ? root : null,
    addEventListener() {}, createElement: element,
  };
  const calls = [];
  const questions = [];
  let stored = signedIn ? example : null;
  let reloads = 0;
  let status = 200;
  let response = { ok: true, data: [] };
  const window = {
    location: { reload() { reloads++; } },
    confirm(text) { questions.push(text); return false; },
  };
  runInNewContext(script, {
    window, document, AbortController, setTimeout, clearTimeout,
    sessionStorage: {
      getItem(name) { assert.equal(name, key); return stored; },
      removeItem(name) { assert.equal(name, key); stored = null; },
      setItem(name, value) {
        if (disabledStorage) throw new Error("blocked");
        assert.equal(name, key);
        stored = value;
      },
    },
    async fetch(path, opts) {
      calls.push({ path, opts });
      if (!status) throw new TypeError("offline");
      return {
        status, ok: status === 200,
        json: async () => ({ ok: true, mode: "webui" }),
        text: async () => JSON.stringify(response),
      };
    },
  });
  return {
    nodes, root, calls, questions, document, window, invoke: window.__TAURI_INTERNALS__.invoke,
    get reloads() { return reloads; },
    get stored() { return stored; },
    get error() { return nodes.get("form").children.find(el => el.attrs.role === "alert"); },
    async submit(token, code = 200) {
      status = code;
      nodes.get("input").value = token;
      await nodes.get("form").events.submit({ preventDefault() {} });
    },
    respond(code, payload) {
      status = code;
      if (payload) response = payload;
    },
  };
}

test("WebUI 登录沿用三语选择，未支持的语言回退英语", () => {
  for (const [lang, label] of [["zh-CN", "访问令牌"], ["ja", "アクセストークン"], ["fr", "Access token"]]) {
    const app = bridge(lang);
    assert.equal(app.nodes.get("label").textContent, label);
    assert.match(app.nodes.get("section").children[1].textContent, /webui-settings\.json/);
    assert.equal(app.nodes.get("input").type, "password");
    assert.equal(app.nodes.get("input").focused, true);
    assert.equal(app.root.inert, true);
    assert.equal(app.calls.length, 0);
  }
});

test("WebUI 先鉴权再保存，无效、离线、过期均不写令牌或刷新", async () => {
  const app = bridge("en");
  await app.submit("bad");
  assert.match(app.error.textContent, /32/);
  assert.equal(app.calls.length, 0);
  await app.submit(example, 401);
  assert.match(app.error.textContent, /expired/);
  await app.submit(example, 0);
  assert.match(app.error.textContent, /server/);
  assert.equal(app.stored, null);
  assert.equal(app.reloads, 0);
  await app.submit(" " + example.toUpperCase() + " ");
  for (const { path, opts } of app.calls) {
    assert.equal(path, "/api/v1/health");
    assert.equal(opts.headers.Authorization, "Bearer " + example);
    assert.equal(opts.redirect, "error");
    assert.equal(opts.credentials, "omit");
  }
  assert.equal(app.stored, example);
  assert.equal(app.nodes.get("input").value, "");
  assert.equal(app.reloads, 1);
  const blocked = bridge("ja", { disabledStorage: true });
  await blocked.submit(example);
  assert.equal(blocked.reloads, 0);
  assert.match(blocked.error.textContent, /セッションストレージ/);
  assert.equal(blocked.nodes.get("button").disabled, false);
});

test("WebUI 选片与忽略各确认一次，随应用换语言，取消不提交", async () => {
  const app = bridge("zh-CN", { signedIn: true });
  const review = (titleIds) => app.invoke("headless_resolve_review", { reviewId: "test", titleIds });
  await assert.rejects(review([7]), { code: "WEBUI_CONFIRM_DECLINED" });
  assert.match(app.questions[0], /保存队列/);
  app.document.documentElement.lang = "ja";
  await assert.rejects(review(null), { code: "WEBUI_CONFIRM_DECLINED" });
  assert.match(app.questions[1], /スキップ/);
  app.document.documentElement.lang = "en";
  await assert.rejects(app.invoke("capture_history_forget", { jobId: "test" }), { code: "WEBUI_CONFIRM_DECLINED" });
  assert.match(app.questions[2], /files will be kept/);
  assert.equal(app.calls.length, 0);
  await app.invoke("capture_history_list");
  assert.equal(app.questions.length, 3);
  app.window.confirm = () => true;
  await review([7]);
  assert.equal(app.calls.length, 2);
  for (const call of app.calls) {
    assert.equal(call.path, "/api/v1/ipc");
    assert.equal(call.opts.headers["X-Blushift-Confirm"], "true");
  }
  assert.deepEqual(JSON.parse(app.calls[1].opts.body).args.titleIds, [7]);
  app.respond(401);
  await assert.rejects(app.invoke("capture_history_list"), { code: "WEBUI_UNAUTHORIZED" });
  assert.equal(app.stored, null);
  assert.match(app.error.textContent, /expired/);
  assert.ok(!app.error.textContent.includes(example));
});

test("WebUI 在提交前按界面语言说明 FLAC 无损重编码，取消不发请求", async () => {
  const app = bridge("zh-CN", { signedIn: true });
  for (const [language, label] of [["zh-CN", /无损重编码/], ["ja", /可逆.*再エンコード/], ["en", /re-encod.*lossless/i]]) {
    app.document.documentElement.lang = language;
    await assert.rejects(app.invoke("chapter_mkv_split", { request: {} }), { code: "WEBUI_CONFIRM_DECLINED" });
    assert.match(app.questions.at(-1), /FLAC/);
    assert.match(app.questions.at(-1), label);
    assert.match(app.questions.at(-1), /TrueHD/);
    await assert.rejects(app.invoke("chapter_mkv_split", { request: { trueHdPreroll: false } }),
      { code: "WEBUI_CONFIRM_DECLINED" });
    assert.doesNotMatch(app.questions.at(-1), /TrueHD/);
    await assert.rejects(app.invoke("chapter_mkv_split", { request: { trueHdPreroll: true } }),
      { code: "WEBUI_CONFIRM_DECLINED" });
    assert.match(app.questions.at(-1), /TrueHD/);
    assert.match(app.questions.at(-1), /VLC/);
    assert.match(app.questions.at(-1), label);
  }
  assert.equal(app.calls.length, 0);
});

test("WebUI 把服务器拆分错误还原为桌面端使用的错误码", async () => {
  const app = bridge("ja", { signedIn: true });
  app.window.confirm = () => true;
  const codes = ["mkv_split_unsupported_track", "mkvextract_not_found", "flac_not_found",
    "mkv_split_audio_failed", "mkv_split_truehd_failed", "mkv_split_subtitle_failed", "mkv_split_timeline_failed", "mkv_split_verify_failed"];
  for (const code of codes) {
    app.respond(500, { ok: false, error: { code, message: "Track 2" } });
    await assert.rejects(app.invoke("chapter_mkv_split", { request: {} }), {
      code, message: `[${code.toUpperCase()}] Track 2`,
    });
  }
  assert.equal(app.stored, example);
  assert.equal(app.calls.length, codes.length);
});

test("WebUI 手选路径始终使用服务器绝对路径，取消保留空值", async () => {
  const app = bridge("en", { signedIn: true });
  app.window.prompt = (message) => { assert.match(message, /folder path on the server/); return null; };
  assert.equal(await app.invoke("dialog_pick_folder"), null);
  app.window.prompt = () => "local.mkv";
  await assert.rejects(app.invoke("dialog_pick_file"), { code: "WEBUI_INVALID_PATH" });
  app.window.prompt = () => " /srv/media/sample.mkv ";
  assert.equal(await app.invoke("dialog_pick_file"), "/srv/media/sample.mkv");
  assert.equal(app.calls.length, 0);
});
