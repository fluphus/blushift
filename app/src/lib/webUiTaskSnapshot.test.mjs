// 运行：node --test app/src/lib/webUiTaskSnapshot.test.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { setImmediate } from "node:timers/promises";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { bdRipActiveScopes, EMPTY_BD_RIP_JOBS, EMPTY_CD_RIP_JOBS } from "./parallelRipJobs.ts";
import {
  bdRipSnapshotReducer,
  cdRipSnapshotReducer,
  discProbeSnapshotReducer,
  subscribeWebUiTaskSnapshot,
} from "./webUiTaskSnapshot.ts";

const bridgeSource = readFileSync(new URL(
  "../../../crates/blushift-engine/src/webui/bridge.rs", import.meta.url,
), "utf8");
const [, bridge] = bridgeSource.match(/const BRIDGE_JS: &str = r##"([\s\S]*?)"##;/);
const token = "0".repeat(32);
const eventsPath = "/api/v1/events";
const statusPath = "/api/v1/status";
const ipcPath = "/api/v1/ipc";

const idleStatus = {
  makemkvRip: { active: [], last: [] },
  cdJob: { active: [], last: [] },
  backup: { active: null, last: null },
  discProbe: { probes: [] },
};

function batch(latestSeq, options = {}) {
  return { ok: true, data: { latestSeq, events: [], gap: false, more: false, ...options } };
}

function response(body, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
    text: async () => typeof body === "string" ? body : JSON.stringify(body),
  };
}

function setup(t) {
  const window = new EventTarget();
  const document = Object.assign(new EventTarget(), {
    head: { appendChild() {} },
    visibilityState: "visible",
    createElement: () => ({ setAttribute() {} }),
  });
  const timers = new Map();
  const urls = [];
  const replies = [];
  let nextTimer = 0;
  runInNewContext(bridge, {
    window, document, CustomEvent,
    sessionStorage: { getItem: () => token },
    fetch: async (url, options) => {
      urls.push(url);
      assert.equal(options.headers.Authorization, `Bearer ${token}`);
      const reply = replies.shift();
      assert.ok(reply, `缺少模拟响应：${url}`);
      assert.equal(url, reply.url);
      return reply.send();
    },
    setTimeout(callback, delay) {
      const id = ++nextTimer;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimeout: (id) => timers.delete(id),
  });
  const priorWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
  const priorHint = Object.getOwnPropertyDescriptor(globalThis, "__BLUSHIFT_WEBUI__");
  Object.defineProperty(globalThis, "window", { configurable: true, value: window });
  Object.defineProperty(globalThis, "__BLUSHIFT_WEBUI__", { configurable: true, value: true });
  t.after(() => {
    if (priorWindow) Object.defineProperty(globalThis, "window", priorWindow);
    else delete globalThis.window;
    if (priorHint) Object.defineProperty(globalThis, "__BLUSHIFT_WEBUI__", priorHint);
    else delete globalThis.__BLUSHIFT_WEBUI__;
    assert.equal(replies.length, 0, "存在未使用的模拟响应");
  });
  const { invoke, transformCallback } = window.__TAURI_INTERNALS__;
  return {
    document, invoke, urls,
    reply(url, body, status) {
      replies.push({ url, send: () => response(body, status) });
    },
    fail(url) {
      replies.push({ url, send: () => { throw new TypeError("offline"); } });
    },
    defer(url, body) {
      const { promise, resolve } = Promise.withResolvers();
      replies.push({ url, send: () => promise });
      return () => resolve(response(body));
    },
    async listen(handler) {
      return invoke("plugin:event|listen", {
        event: "cd://event",
        handler: transformCallback(handler),
      });
    },
    async tick(delay = 1000) {
      assert.equal(timers.size, 1);
      const [[id, timer]] = timers;
      assert.equal(timer.delay, delay);
      timers.delete(id);
      timer.callback();
      await setImmediate();
    },
  };
}

test("WebUI IPC 恢复业务错误前缀，同时保留结构化错误码和 HTTP 兜底", async (t) => {
  const app = setup(t);
  const busy = { ok: false, error: { code: "drive_busy", message: "光驱被占用" } };
  for (const status of [200, 409]) {
    app.reply(ipcPath, busy, status);
    await assert.rejects(app.invoke("cd_job_status"), {
      code: "drive_busy",
      message: "[DRIVE_BUSY] 光驱被占用",
    });
  }
  app.reply(ipcPath, {
    ok: false, error: { code: "invalid_path", message: "[MEDIA_ACCESS_OUTSIDE_ROOT] 超出目录" },
  }, 400);
  await assert.rejects(app.invoke("cd_job_status"), {
    code: "invalid_path", message: "[MEDIA_ACCESS_OUTSIDE_ROOT] 超出目录",
  });
  app.reply(ipcPath, { ok: false, error: { code: "drive_busy", message: "[MPV] 正在播放" } });
  await assert.rejects(app.invoke("cd_job_status"), {
    code: "drive_busy", message: "[DRIVE_BUSY] [MPV] 正在播放",
  });
  app.reply(ipcPath, { ok: false, error: { code: "drive_busy", message: "[drive_busy]" } });
  await assert.rejects(app.invoke("cd_job_status"), { code: "drive_busy", message: "[DRIVE_BUSY]" });
  app.reply(ipcPath, { ok: false, error: { code: "command_failed", message: "执行失败" } });
  await assert.rejects(app.invoke("cd_job_status"), { code: "command_failed", message: "执行失败" });
  app.reply(ipcPath, "Bad Gateway", 502);
  await assert.rejects(app.invoke("cd_job_status"), { code: "HTTP_502", message: "HTTP 502" });
  app.reply(ipcPath, { ok: true, data: { active: [] } });
  const result = await app.invoke("cd_job_status");
  assert.ok(Array.isArray(result.active) && result.active.length === 0);
});

test("gap 与 more 同时出现时，各组件共享一次快照，并从最新游标继续", async (t) => {
  const app = setup(t);
  const live = [];
  const global = [];
  const panel = [];
  let monitoredCd = EMPTY_CD_RIP_JOBS;
  const unsubscribe = subscribeWebUiTaskSnapshot((snapshot) => {
    global.push(snapshot);
    monitoredCd = cdRipSnapshotReducer(monitoredCd, {
      type: "webUiSnapshot",
      status: snapshot.status.cdJob,
      requestedAt: snapshot.requestedAt,
    });
  });
  subscribeWebUiTaskSnapshot((snapshot) => panel.push(snapshot));
  await app.listen((event) => live.push(event.payload));
  app.reply(eventsPath, batch(10));
  await app.tick(0);
  app.reply(`${eventsPath}?after=10`, batch(300, {
    gap: true, more: true, events: [{ seq: 50, event: "cd://event", payload: "retained" }],
  }));
  await app.tick();
  app.reply(`${eventsPath}?after=50`, batch(300));
  const cdActive = {
    jobId: "cd-100-1", drive: "G", phase: "reading", percent: 60, message: "",
    startedAt: "2026-12-12T00:00:00.000Z",
  };
  const complete = app.defer(statusPath, {
    ok: true,
    data: { ...idleStatus, cdJob: { active: [cdActive], last: [] } },
  });
  await app.tick(0);
  app.document.dispatchEvent(new Event("visibilitychange"));
  await app.tick(0);
  assert.deepEqual(global, []);
  complete();
  await setImmediate();
  assert.equal(global.length, 1);
  assert.equal(global[0], panel[0]);
  assert.equal(panel.length, 1);
  assert.equal(monitoredCd.byDrive["cd:G"].active, cdActive);
  assert.deepEqual(live, ["retained"]);
  unsubscribe();

  app.reply(`${eventsPath}?after=300`, batch(301, {
    events: [{ seq: 301, event: "cd://event", payload: "current" }],
  }));
  await app.tick();
  assert.deepEqual(live, ["retained", "current"]);
  assert.equal(panel.length, 1);
  assert.deepEqual(app.urls, [
    eventsPath, `${eventsPath}?after=10`, `${eventsPath}?after=50`, statusPath, `${eventsPath}?after=300`,
  ]);
});

test("服务重启后即使新队列序号已超过旧游标，实例标识变化也触发快照", async (t) => {
  const app = setup(t);
  const snapshots = [];
  const live = [];
  subscribeWebUiTaskSnapshot((snapshot) => snapshots.push(snapshot.status));
  await app.listen((event) => live.push(event.payload));
  app.reply(eventsPath, batch(10, { streamId: "old" }));
  await app.tick(0);
  app.reply(`${eventsPath}?after=10`, batch(12, { streamId: "new", events: [
    { seq: 11, event: "cd://event", payload: "before restart snapshot" },
  ] }));
  await app.tick();
  app.reply(`${eventsPath}?after=0`, batch(12, { streamId: "new", events: [
    { seq: 11, event: "cd://event", payload: "before restart snapshot" },
  ] }));
  app.reply(statusPath, { ok: true, data: idleStatus });
  await app.tick(0);
  app.reply(`${eventsPath}?after=12`, batch(12, { streamId: "new" }));
  await app.tick();
  assert.deepEqual(snapshots, [idleStatus]);
  assert.deepEqual(live, ["before restart snapshot"]);
});

test("旧服务的游标回退也触发快照", async (t) => {
  const app = setup(t);
  const snapshots = [];
  subscribeWebUiTaskSnapshot((snapshot) => snapshots.push(snapshot.status));
  await app.listen(() => assert.fail("重置批次不得回放旧进度"));
  app.reply(eventsPath, batch(12));
  await app.tick(0);
  app.reply(`${eventsPath}?after=12`, batch(0));
  app.reply(statusPath, { ok: true, data: idleStatus });
  await app.tick();
  app.reply(`${eventsPath}?after=0`, batch(0));
  await app.tick();
  assert.deepEqual(snapshots, [idleStatus]);
});

test("重连保留可续传事件，快照失败后重试直到完成", async (t) => {
  const app = setup(t);
  const received = [];
  subscribeWebUiTaskSnapshot(() => received.push("snapshot"));
  await app.listen((event) => received.push(event.payload));
  app.reply(eventsPath, batch(1));
  await app.tick(0);
  app.fail(`${eventsPath}?after=1`);
  await app.tick();
  app.fail(`${eventsPath}?after=1`);
  await app.tick(2000);
  app.reply(`${eventsPath}?after=1`, batch(3, { more: true, events: [
    { seq: 2, event: "cd://event", payload: "resumed" },
  ] }));
  await app.tick(4000);
  app.reply(`${eventsPath}?after=2`, batch(3));
  app.reply(statusPath, "unavailable", 503);
  await app.tick(0);
  assert.deepEqual(received, ["resumed"]);
  app.reply(`${eventsPath}?after=3`, batch(3));
  app.reply(statusPath, { ok: true, data: idleStatus });
  await app.tick(2000);
  app.reply(`${eventsPath}?after=3`, batch(3));
  await app.tick();
  assert.deepEqual(received, ["resumed", "snapshot"]);
  assert.equal(app.urls.filter((url) => url === statusPath).length, 2);
});

test("恢复快照校准活动进度，释放过期任务并保留请求之后的本地启动", () => {
  const bd = { jobId: "bd-F", drive: "F", phase: "ripping", percent: 15, message: "" };
  const cd = { jobId: "cd-100-1", drive: "G", phase: "reading", percent: 25, message: "" };
  const startedAt = "2026-12-12T00:00:00.000Z";
  const probe = { probeId: "probe-F", drive: "F", elapsedMs: 100, phase: "probing", message: "" };
  let bdState = bdRipSnapshotReducer(EMPTY_BD_RIP_JOBS, { type: "event", event: bd, now: 10 });
  let cdState = cdRipSnapshotReducer(EMPTY_CD_RIP_JOBS, { type: "event", event: cd, now: 10 });
  let probeState = discProbeSnapshotReducer({}, {
    type: "sync", probes: [{ key: "disc:F", probe }], now: 10,
  });
  const arrivedAfterRequest = { ...cd, jobId: "cd-101-1", drive: "H" };
  cdState = cdRipSnapshotReducer(cdState, { type: "started", ...arrivedAfterRequest, now: 30 });

  bdState = bdRipSnapshotReducer(bdState, {
    type: "webUiSnapshot", requestedAt: 20,
    status: { active: [{ ...bd, percent: 70, startedAt }], last: [] },
  });
  cdState = cdRipSnapshotReducer(cdState, {
    type: "webUiSnapshot", requestedAt: 20,
    status: { active: [{ ...cd, percent: 80, startedAt }], last: [] },
  });
  assert.equal(bdState.byScope["disc:F"].progress, null);
  assert.equal(bdState.byScope["disc:F"].active.percent, 70);
  assert.equal(cdState.byDrive["cd:G"].progress, null);
  assert.equal(cdState.byDrive["cd:G"].active.percent, 80);

  bdState = bdRipSnapshotReducer(bdState, {
    type: "webUiSnapshot", status: idleStatus.makemkvRip, requestedAt: 25,
  });
  cdState = cdRipSnapshotReducer(cdState, {
    type: "webUiSnapshot", status: idleStatus.cdJob, requestedAt: 25,
  });
  probeState = discProbeSnapshotReducer(probeState, {
    type: "webUiSnapshot", status: [], requestedAt: 25,
  });
  assert.deepEqual(bdRipActiveScopes(bdState), []);
  assert.equal(cdState.byDrive["cd:G"].jobId, null);
  assert.equal(cdState.byDrive["cd:H"].jobId, arrivedAfterRequest.jobId);
  assert.equal(probeState["disc:F"].status, "idle");
  assert.equal(probeState["disc:F"].probeId, null);
});
